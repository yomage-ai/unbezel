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

/// Chroma subsampling format for hardware video encoding and decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChromaFormat {
    /// Standard 4:2:0 subsampled chroma (`NV12` / `P010`).
    #[default]
    Yuv420,
    /// Full-resolution 4:4:4 chroma for sharp desktop text and UI edges (HEVC `RExt`).
    Yuv444,
}

impl ChromaFormat {
    /// Short human-readable chroma format name for logs and telemetry.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Yuv420 => "4:2:0",
            Self::Yuv444 => "4:4:4",
        }
    }
}

/// Component bit depth per color channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BitDepth {
    /// Standard 8-bit SDR color depth.
    #[default]
    Bit8,
    /// 10-bit wide-gamut / HDR color depth (HEVC `Main10` / `P010`).
    Bit10,
}

impl BitDepth {
    /// Number of bits per color component (`8` or `10`).
    pub const fn bits(self) -> u8 {
        match self {
            Self::Bit8 => 8,
            Self::Bit10 => 10,
        }
    }

    /// Short human-readable bit-depth label for logs and telemetry.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bit8 => "8-bit",
            Self::Bit10 => "10-bit",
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
    /// Whether synchronized 48 kHz stereo system audio capture should be enabled when supported.
    pub capture_audio: bool,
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
            capture_audio: false,
            queue_depth: 2,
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
    pub chroma_format: ChromaFormat,
    pub bit_depth: BitDepth,
    pub hdr: bool,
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
            max_keyframe_interval: 0,
            chroma_format: ChromaFormat::Yuv420,
            bit_depth: BitDepth::Bit8,
            hdr: false,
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
    pub chroma_format: ChromaFormat,
    pub bit_depth: BitDepth,
    pub hdr: bool,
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
            chroma_format: ChromaFormat::Yuv420,
            bit_depth: BitDepth::Bit8,
            hdr: false,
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

/// Telemetry from zero-copy GPU surface plane binding / presentation
/// (e.g. macOS `IOSurface` -> `CVMetalTextureCache` -> `MTLTexture`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuPresentTiming {
    /// Time spent binding the surface planes into GPU textures (microseconds).
    pub bind_latency_us: u64,
    /// Number of GPU texture planes bound (`1` for packed BGRA8, `2` for bi-planar NV12/P010/YUV444).
    pub plane_count: u8,
    /// Surface width in pixels.
    pub width: u32,
    /// Surface height in pixels.
    pub height: u32,
    /// Logical pixel format of the presented surface.
    pub pixel_format: PixelFormat,
    /// Native OS GPU surface identifier (macOS `IOSurfaceID`, `0` if unavailable).
    pub surface_id: u32,
    /// `true` when GPU textures were bound directly to unified/VRAM memory with zero CPU copy.
    pub zero_copy: bool,
    /// Plane 0 GPU texture width in texels.
    pub plane0_width: u32,
    /// Plane 0 GPU texture height in texels.
    pub plane0_height: u32,
    /// Plane 1 (chroma) GPU texture width in texels (`0` for single-plane formats).
    pub plane1_width: u32,
    /// Plane 1 (chroma) GPU texture height in texels (`0` for single-plane formats).
    pub plane1_height: u32,
    /// Plane 0 Metal `MTLPixelFormat` raw value (`0` on non-Metal backends).
    pub plane0_mtl_pixel_format: u32,
    /// Plane 1 Metal `MTLPixelFormat` raw value (`0` for single-plane or non-Metal backends).
    pub plane1_mtl_pixel_format: u32,
}

impl Default for GpuPresentTiming {
    fn default() -> Self {
        Self {
            bind_latency_us: 0,
            plane_count: 0,
            width: 0,
            height: 0,
            pixel_format: PixelFormat::Bgra8,
            surface_id: 0,
            zero_copy: false,
            plane0_width: 0,
            plane0_height: 0,
            plane1_width: 0,
            plane1_height: 0,
            plane0_mtl_pixel_format: 0,
            plane1_mtl_pixel_format: 0,
        }
    }
}

/// Telemetry from single-pass GPU hybrid mask compositing + Contrast-Adaptive Sharpening (CAS)
/// executed directly over zero-copy `IOSurface` planes (`MacMetalSurfacePresenter::compose_hybrid_cas`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GpuComposeTiming {
    /// Time spent zero-copy binding `IOSurface` planes into `MTLTexture`s (microseconds).
    pub bind_latency_us: u64,
    /// GPU compute kernel execution time (YUV->RGB + optional `R8UI` hybrid mask + CAS) in microseconds.
    pub gpu_compose_us: u64,
    /// Optional unified-memory readback time into caller RGBA buffer (`0` when GPU-only).
    pub readback_us: u64,
    /// Total end-to-end presenter call latency in microseconds.
    pub total_us: u64,
    /// Output width in pixels.
    pub width: u32,
    /// Output height in pixels.
    pub height: u32,
    /// Native OS GPU surface identifier (macOS `IOSurfaceID`).
    pub surface_id: u32,
    /// `true` when video planes were zero-copy bound directly from `IOSurface` VRAM.
    pub zero_copy: bool,
    /// `true` when Contrast-Adaptive Sharpening (CAS) ran on video pixels.
    pub cas_applied: bool,
    /// `true` when an `R8UI` hybrid tile mask composited lossless tiles with hardware video.
    pub hybrid_mask_applied: bool,
    /// Number of tiles preserved bit-exact from the crisp lossless overlay (`mask == 0`).
    pub sharp_tiles: u32,
    /// Number of tiles rendered from the zero-copy hardware video surface (`mask != 0`).
    pub video_tiles: u32,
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

    /// Updates only the clamped dirty rectangles inside an already-valid tightly-packed BGRA8
    /// buffer `dst` (`width * height * 4` bytes).
    ///
    /// GPU/OS capture surfaces override this to read back only the dirty sub-rectangles instead of
    /// the full frame. The default implementation falls back to [`Self::read_bgra_into`].
    fn read_bgra_rects_into(&self, dst: &mut [u8], rects: &[DirtyRect]) -> HwResult<()> {
        let _ = rects;
        self.read_bgra_into(dst)
    }

    /// Convenience helper allocating and returning a tightly-packed BGRA8 frame buffer.
    fn read_bgra(&self) -> HwResult<Vec<u8>> {
        let len = PixelFormat::bgra_byte_len(self.width(), self.height())?;
        let mut buf = vec![0u8; len];
        self.read_bgra_into(&mut buf)?;
        Ok(buf)
    }

    /// Copies the surface pixels into `dst` as tightly-packed RGBA8 (`width * height * 4` bytes),
    /// performing color conversion from NV12/P010/YUV444 directly when supported.
    ///
    /// The default implementation delegates to [`Self::read_bgra_into`] and swaps B/R channels
    /// in-place with zero extra allocation; platform backends such as `MacSurface` override this
    /// with a direct single-pass conversion.
    fn read_rgba_into(&self, dst: &mut [u8]) -> HwResult<()> {
        let expected = PixelFormat::bgra_byte_len(self.width(), self.height())?;
        if dst.len() < expected {
            return Err(HwError::InvalidInput(format!(
                "destination buffer too small: need {expected}, got {}",
                dst.len()
            )));
        }
        self.read_bgra_into(&mut dst[..expected])?;
        let (pixels, _) = dst[..expected].as_chunks_mut::<4>();
        for px in pixels {
            px.swap(0, 2);
        }
        Ok(())
    }

    /// Convenience helper allocating and returning a tightly-packed RGBA8 frame buffer.
    fn read_rgba(&self) -> HwResult<Vec<u8>> {
        let len = PixelFormat::bgra_byte_len(self.width(), self.height())?;
        let mut buf = vec![0u8; len];
        self.read_rgba_into(&mut buf)?;
        Ok(buf)
    }

    /// Hardware-scales the surface to `(dst_w, dst_h)` and writes tightly-packed RGBA8 pixels
    /// (`dst_w * dst_h * 4` bytes) into `dst`.
    ///
    /// Returns `Ok(true)` when handled in hardware (having populated `dst[..dst_w * dst_h * 4]`),
    /// or `Ok(false)` when hardware scaling is unsupported so callers fall back to
    /// [`Self::read_rgba_into`] plus CPU scaling.
    fn read_rgba_scaled_into(&self, dst_w: u32, dst_h: u32, dst: &mut [u8]) -> HwResult<bool> {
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
        Ok(false)
    }

    /// Returns `true` when [`Self::read_rgba_scaled_into`] is guaranteed to populate every pixel
    /// with opaque alpha (`0xFF`), allowing callers to skip a redundant full-frame alpha pass.
    fn read_rgba_scaled_guarantees_opaque(&self) -> bool {
        false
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

    fn read_bgra_rects_into(&self, dst: &mut [u8], rects: &[DirtyRect]) -> HwResult<()> {
        if dst.len() < self.bgra.len() {
            return Err(HwError::InvalidInput(format!(
                "destination buffer too small: need {}, got {}",
                self.bgra.len(),
                dst.len()
            )));
        }
        let stride = (self.width as usize) * 4;
        for rect in rects {
            let Some(clamped) = rect.clamp_to(self.width, self.height) else {
                continue;
            };
            let x_off = (clamped.x as usize) * 4;
            let row_bytes = (clamped.width as usize) * 4;
            let y_start = clamped.y as usize;
            let y_end = y_start + (clamped.height as usize);
            for y in y_start..y_end {
                let row_off = y * stride + x_off;
                dst[row_off..row_off + row_bytes]
                    .copy_from_slice(&self.bgra[row_off..row_off + row_bytes]);
            }
        }
        Ok(())
    }

    fn read_rgba_into(&self, dst: &mut [u8]) -> HwResult<()> {
        if dst.len() < self.bgra.len() {
            return Err(HwError::InvalidInput(format!(
                "destination buffer too small: need {}, got {}",
                self.bgra.len(),
                dst.len()
            )));
        }
        let (src_px, _) = self.bgra.as_chunks::<4>();
        let (dst_px, _) = dst[..self.bgra.len()].as_chunks_mut::<4>();
        for (d, s) in dst_px.iter_mut().zip(src_px.iter()) {
            *d = [s[2], s[1], s[0], s[3]];
        }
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

/// Configuration mapping OS desktop cursor coordinates onto a captured display's stream pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorCaptureConfig {
    /// Virtual desktop logical X origin of the captured display.
    pub display_origin_x: f32,
    /// Virtual desktop logical Y origin of the captured display.
    pub display_origin_y: f32,
    /// Logical width of the captured display in OS points/pixels.
    pub logical_width: u32,
    /// Logical height of the captured display in OS points/pixels.
    pub logical_height: u32,
    /// Output stream framebuffer width in pixels.
    pub stream_width: u32,
    /// Output stream framebuffer height in pixels.
    pub stream_height: u32,
}

/// Snapshot of the host OS hardware cursor position, visibility, and optional BGRA8 bitmap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorSnapshot {
    /// Cursor X position in output stream framebuffer pixels.
    pub x: i32,
    /// Cursor Y position in output stream framebuffer pixels.
    pub y: i32,
    /// Whether the cursor is visible on the captured display.
    pub visible: bool,
    /// Deterministic non-zero 64-bit shape hash (`0` when shape bitmap is unavailable).
    pub shape_id: u64,
    /// Cursor bitmap width in pixels (`1..=64` when `bgra_pixels.is_some()`).
    pub width: u16,
    /// Cursor bitmap height in pixels (`1..=64` when `bgra_pixels.is_some()`).
    pub height: u16,
    /// Hotspot X offset in bitmap pixels.
    pub hotspot_x: u16,
    /// Hotspot Y offset in bitmap pixels.
    pub hotspot_y: u16,
    /// Packed straight/premultiplied BGRA8 pixels (`Some` only when `shape_id != last_shape_id`).
    pub bgra_pixels: Option<Vec<u8>>,
}

/// Metadata describing one captured 48 kHz interleaved PCM audio chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioChunkMeta {
    /// Sample rate in Hz (canonical `48_000`).
    pub sample_rate_hz: u32,
    /// Channel count (`2` = stereo).
    pub channels: u8,
    /// Samples per channel (`240` = 5 ms @ 48 kHz).
    pub frame_samples: u16,
    /// Monotonic capture timestamp in microseconds.
    pub capture_ts_us: u64,
}
