//! Windows zero-copy GPU remote screen presentation (`D3D11` + `DirectComposition`) and
//! single-pass HLSL Compute Shader hybrid `R8UI` tile mask + AMD `FidelityFX` CAS composer.
//!
//! # Architecture
//! - **Pure-Rust cross-platform core** (compiled & tested on macOS, Linux, and Windows):
//!   - [`WinColorSpace`] & [`WinCasUniforms`]: 16-byte-aligned constant buffer layout and Q10 YUV->RGB
//!     color matrix parameters with exact parity against macOS `MacMetalSurfacePresenter`.
//!   - [`HYBRID_CAS_HLSL_SOURCE`] & [`validate_hybrid_cas_hlsl`]: Shader Model 5.0 (`cs_5_0`) HLSL
//!     compute kernel for `BGRA8` / `NV12` / `P010` zero-copy texture binding, bit-exact `mask == 0`
//!     4:4:4 lossless tile preservation, and AMD `FidelityFX` CAS sharpening on video tiles (`mask != 0`).
//!   - [`WinPresentLayout`]: DPI-aware physical pixel geometry, `DirectComposition` visual offset/scale
//!     transform, clip rectangle, and backdrop RGBA computation.
//!   - [`WinHostLifecycleState`]: Deterministic attach / resize / present-dedup / hide / detach /
//!     `DXGI_ERROR_DEVICE_REMOVED` & `DXGI_ERROR_DEVICE_RESET` recovery state machine.
//! - **Windows COM / Win32 FFI backend** (strictly confined to private `#[cfg(target_os = "windows")] mod ffi`):
//!   - [`WinD3D11HybridCasComposer`]: Single-pass D3D11 compute shader composer mirroring
//!     `MacMetalSurfacePresenter` (`compose_hybrid_cas` and `compose_hybrid_cas_to_surface`).
//!   - [`WinVideoLayerHost`]: Zero-copy `IDCompositionDevice` / `IDCompositionTarget` /
//!     `IDCompositionVisual` + `IDXGISwapChain1` (`CreateSwapChainForComposition`,
//!     `DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL`, `DXGI_SCALING_STRETCH`, `DXGI_ALPHA_MODE_IGNORE` /
//!     `PREMULTIPLIED`) presenter attaching directly to a Win32 `HWND` with zero CPU readback.

#[cfg(target_os = "windows")]
use std::fmt;
use std::mem::size_of;

use crate::error::{HwError, HwResult};
use crate::types::PixelFormat;

/// Compute shader threadgroup edge length (`16x16x1` = 256 threads, matching Metal `MTLSizeMake(16, 16, 1)`).
pub const HYBRID_CAS_THREADGROUP_SIZE: u32 = 16;

/// HLSL compute shader entry-point symbol name.
pub const HYBRID_CAS_ENTRY_POINT: &str = "unbezel_hybrid_cas_compose";

/// HLSL shader profile target compiled via `D3DCompile`.
pub const HYBRID_CAS_TARGET: &str = "cs_5_0";

/// Maximum swapchain / render-target edge accepted by D3D11 feature level 11.0+.
pub const MAX_D3D11_SURFACE_DIM: u32 = 16_384;

/// Maximum consecutive GPU device-lost recovery attempts before falling back cleanly to CPU.
pub const MAX_CONSECUTIVE_DEVICE_LOST_RECOVERIES: u32 = 2;

/// Raw `HRESULT` for `DXGI_ERROR_DEVICE_REMOVED` (`0x887A0005`).
pub const HRESULT_DXGI_ERROR_DEVICE_REMOVED: i32 = 0x887A_0005_u32.cast_signed();

/// Raw `HRESULT` for `DXGI_ERROR_DEVICE_RESET` (`0x887A0007`).
pub const HRESULT_DXGI_ERROR_DEVICE_RESET: i32 = 0x887A_0007_u32.cast_signed();

/// Minimum CAS sharpness threshold above which Contrast-Adaptive Sharpening executes
/// (matches `mac_vt.m`: `u.cas_sharpness > 0.001f`).
pub const CAS_ACTIVE_EPSILON: f32 = 0.001;

/// Shader Model 5.0 (`cs_5_0`) HLSL compute kernel performing single-pass:
/// 1. Optional `R8_UINT` hybrid tile mask check (`mask == 0` writes crisp 4:4:4 `lossless_tex`
///    pixels bit-exact with zero error and returns immediately before video sampling or CAS).
/// 2. Zero-copy `BGRA8` / `NV12` / `P010` / `YUV444-8` / `YUV444-10` video plane sampling with
///    hardware bilinear 4:2:0 chroma upsampling (`SampleLevel` at mip 0) and exact Q10 BT.709 /
///    BT.2020 / BT.601 YUV->RGB conversion matching `mac_vt.m`.
/// 3. Optional AMD `FidelityFX` Contrast-Adaptive Sharpening (CAS) on video tiles (`mask != 0` or
///    pure video mode when `cas_sharpness > 0.001f`).
pub const HYBRID_CAS_HLSL_SOURCE: &str = r"
cbuffer CasUniforms : register(b0) {
    uint width;
    uint height;
    uint tile_size;
    uint mask_cols;
    uint mask_rows;
    uint mode;          // 0=BGRA8, 1=NV12, 2=P010, 3=YUV444-8, 4=YUV444-10
    uint has_mask;      // 0=pure video, 1=R8UI hybrid mask + lossless overlay
    uint _pad0;
    float cas_sharpness;
    float y_off;
    float c_y;
    float c_rv;
    float c_gu;
    float c_gv;
    float c_bu;
    float inv_scale;
};

Texture2D<float4> plane0 : register(t0);
Texture2D<float4> plane1 : register(t1);
Texture2D<float4> lossless_tex : register(t2);
Texture2D<uint> mask_tex : register(t3);
RWTexture2D<unorm float4> out_tex : register(u0);

SamplerState uv_linear : register(s0);
SamplerState uv_point : register(s1);

float3 sample_video_rgb(uint2 pos) {
    uint2 p = uint2(min(pos.x, width - 1u), min(pos.y, height - 1u));
    if (mode == 0u) {
        return plane0.Load(int3(p, 0)).rgb;
    }

    float y_raw = plane0.Load(int3(p, 0)).r;
    float2 uv_raw;
    if (mode == 1u || mode == 2u) {
        // Hardware bilinear 4:2:0 chroma upsampling eliminates 2x2 color staircase artifacts
        // on colored desktop text and icons.
        float2 uv_coord = (float2(p) + 0.5f) / float2((float)width, (float)height);
        uv_raw = plane1.SampleLevel(uv_linear, uv_coord, 0.0f).rg;
    } else {
        // Exact 1:1 chroma fetch for full-resolution 4:4:4 planes.
        uint p1_w = 1u;
        uint p1_h = 1u;
        plane1.GetDimensions(p1_w, p1_h);
        float2 uv_coord = (float2(min(p.x, max(p1_w, 1u) - 1u), min(p.y, max(p1_h, 1u) - 1u)) + 0.5f)
            / float2((float)max(p1_w, 1u), (float)max(p1_h, 1u));
        uv_raw = plane1.SampleLevel(uv_point, uv_coord, 0.0f).rg;
    }

    float yv;
    float uu;
    float vv;
    if (mode == 2u || mode == 4u) {
        // P010 / 10-bit bi-planar: 10-bit code placed in upper bits of R16_UNORM.
        const float s10 = 65535.0f / 64.0f;
        yv = y_raw * s10 - y_off;
        uu = uv_raw.x * s10 - 512.0f;
        vv = uv_raw.y * s10 - 512.0f;
    } else {
        yv = y_raw * 255.0f - y_off;
        uu = uv_raw.x * 255.0f - 128.0f;
        vv = uv_raw.y * 255.0f - 128.0f;
    }

    float ys = c_y * yv;
    float r = (ys + c_rv * vv) * inv_scale;
    float g = (ys + c_gu * uu + c_gv * vv) * inv_scale;
    float b = (ys + c_bu * uu) * inv_scale;
    return saturate(float3(r, g, b));
}

[numthreads(16, 16, 1)]
void unbezel_hybrid_cas_compose(uint3 gid : SV_DispatchThreadID) {
    if (gid.x >= width || gid.y >= height) {
        return;
    }

    if (has_mask != 0u) {
        uint tx = min(gid.x / tile_size, mask_cols - 1u);
        uint ty = min(gid.y / tile_size, mask_rows - 1u);
        uint m = mask_tex.Load(int3(tx, ty, 0));
        if (m == 0u) {
            out_tex[gid.xy] = lossless_tex.Load(int3(gid.xy, 0));
            return;
        }
    }

    float3 c = sample_video_rgb(gid.xy);
    if (cas_sharpness > 0.001f) {
        uint xm = (gid.x > 0u) ? (gid.x - 1u) : 0u;
        uint xp = min(gid.x + 1u, width - 1u);
        uint ym = (gid.y > 0u) ? (gid.y - 1u) : 0u;
        uint yp = min(gid.y + 1u, height - 1u);
        float3 n = sample_video_rgb(uint2(gid.x, ym));
        float3 s = sample_video_rgb(uint2(gid.x, yp));
        float3 w = sample_video_rgb(uint2(xm, gid.y));
        float3 e = sample_video_rgb(uint2(xp, gid.y));
        float3 mn = min(c, min(min(n, s), min(w, e)));
        float3 mx = max(c, max(max(n, s), max(w, e)));
        float3 amp = sqrt(saturate(min(mn, 1.0f - mx) / max(mx, float3(1e-4f, 1e-4f, 1e-4f))));
        float peak = -1.0f / lerp(8.0f, 5.0f, saturate(cas_sharpness));
        float3 wt = amp * peak;
        c = saturate((c + wt * (n + s + w + e)) / (1.0f + 4.0f * wt));
    }

    out_tex[gid.xy] = float4(c, 1.0f);
}
";

/// YCbCr matrix and range profile used by [`WinCasUniforms`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WinColorSpace {
    /// Rec.709 studio/video range (`16..235` / `64..940`), standard for hardware HEVC/H.264.
    #[default]
    Bt709Studio,
    /// Rec.709 full range (`0..255` / `0..1023`).
    Bt709Full,
    /// Rec.2020 studio/video range (10-bit wide-gamut / HDR P010).
    Bt2020Studio,
    /// Rec.2020 full range.
    Bt2020Full,
    /// Rec.601 studio/video range.
    Bt601Studio,
    /// Rec.601 full range.
    Bt601Full,
}

impl WinColorSpace {
    /// Returns `(c_y, c_rv, c_gu, c_gv, c_bu)` Q10 fixed-point coefficients identical to
    /// `mac_vt.m::yuv_q10_coeffs`.
    pub const fn q10_coeffs(self) -> (i32, i32, i32, i32, i32) {
        match self {
            Self::Bt601Studio => (1192, 1634, -401, -833, 2066),
            Self::Bt601Full => (1024, 1436, -352, -731, 1815),
            Self::Bt2020Studio => (1192, 1719, -192, -666, 2193),
            Self::Bt2020Full => (1024, 1510, -168, -585, 1927),
            Self::Bt709Studio => (1192, 1836, -218, -546, 2163),
            Self::Bt709Full => (1024, 1613, -192, -479, 1900),
        }
    }

    /// Returns `true` when luma uses full `0..255` / `0..1023` excursion instead of studio range.
    pub const fn is_full_range(self) -> bool {
        matches!(self, Self::Bt709Full | Self::Bt2020Full | Self::Bt601Full)
    }

    /// Encodes this color space into the legacy `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` bitfield
    /// (`bit 2`: `YCbCr_Matrix` `0 = BT.601`, `1 = BT.709+`; `bits 4..=5`: `Nominal_Range`
    /// `1 = studio 16..235`, `2 = full 0..255`).
    pub const fn d3d11_vp_input_color_space_bitfield(self) -> u32 {
        let ycbcr_matrix = match self {
            Self::Bt601Studio | Self::Bt601Full => 0u32,
            Self::Bt709Studio | Self::Bt709Full | Self::Bt2020Studio | Self::Bt2020Full => 1u32,
        };
        let nominal_range = if self.is_full_range() { 2u32 } else { 1u32 };
        (ycbcr_matrix << 2) | (nominal_range << 4)
    }
}

/// Optional hybrid lossless overlay + `R8UI` tile mask passed into GPU compositing.
#[derive(Debug, Clone, Copy)]
pub struct HybridOverlayInput<'a> {
    /// Packed RGBA8 lossless compositor pixels (`width * height * 4` bytes).
    pub lossless_rgba: &'a [u8],
    /// `R8UI` tile mask (`mask_cols * mask_rows` bytes): `0` preserves crisp lossless pixels,
    /// non-zero selects hardware video + optional CAS sharpening.
    pub tile_mask_r8: &'a [u8],
    /// Number of tile columns in `tile_mask_r8`.
    pub mask_cols: u32,
    /// Number of tile rows in `tile_mask_r8`.
    pub mask_rows: u32,
    /// Tile edge size in pixels (typically `32` or `64`).
    pub tile_size: u32,
}

impl HybridOverlayInput<'_> {
    /// Validates mask dimensions, lossless buffer length, and counts `(sharp_tiles, video_tiles)`.
    pub fn validate_and_count(&self, width: u32, height: u32) -> HwResult<(u32, u32)> {
        let expected_rgba = PixelFormat::bgra_byte_len(width, height)?;
        if self.lossless_rgba.len() < expected_rgba {
            return Err(HwError::InvalidInput(format!(
                "lossless_rgba buffer smaller than {expected_rgba} bytes (got {})",
                self.lossless_rgba.len()
            )));
        }
        let expected_mask = (self.mask_cols as usize)
            .checked_mul(self.mask_rows as usize)
            .ok_or_else(|| {
                HwError::InvalidInput("tile mask dimensions overflow usize".to_owned())
            })?;
        if self.mask_cols == 0
            || self.mask_rows == 0
            || self.tile_size == 0
            || self.tile_mask_r8.len() < expected_mask
        {
            return Err(HwError::InvalidInput(format!(
                "invalid R8UI tile mask: len={} cols={} rows={} tile_size={}",
                self.tile_mask_r8.len(),
                self.mask_cols,
                self.mask_rows,
                self.tile_size,
            )));
        }
        let mut sharp_tiles = 0u32;
        let mut video_tiles = 0u32;
        for &cell in &self.tile_mask_r8[..expected_mask] {
            if cell == 0 {
                sharp_tiles = sharp_tiles.saturating_add(1);
            } else {
                video_tiles = video_tiles.saturating_add(1);
            }
        }
        Ok((sharp_tiles, video_tiles))
    }
}

/// 16-byte-aligned D3D11 constant buffer (`cbuffer CasUniforms : register(b0)`), 64 bytes exact.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WinCasUniforms {
    pub width: u32,
    pub height: u32,
    pub tile_size: u32,
    pub mask_cols: u32,
    pub mask_rows: u32,
    /// `0` = BGRA8, `1` = NV12, `2` = P010, `3` = YUV444-8, `4` = YUV444-10.
    pub mode: u32,
    /// `0` = pure video, `1` = `R8UI` hybrid tile mask + lossless overlay.
    pub has_mask: u32,
    /// Reserved alignment padding (always `0`).
    pub reserved: u32,
    pub cas_sharpness: f32,
    pub y_off: f32,
    pub c_y: f32,
    pub c_rv: f32,
    pub c_gu: f32,
    pub c_gv: f32,
    pub c_bu: f32,
    pub inv_scale: f32,
}

const _: () = assert!(size_of::<WinCasUniforms>() == 64);
const _: () = assert!(size_of::<WinCasUniforms>().is_multiple_of(16));

/// Clamps CAS sharpness into `0.0..=1.0`, mapping `NaN` or negative values to `0.0`.
pub fn sanitize_cas_sharpness(sharpness: f32) -> f32 {
    if sharpness.is_finite() && sharpness > 0.0 {
        sharpness.min(1.0)
    } else {
        0.0
    }
}

impl WinCasUniforms {
    /// Builds validated shader constants matching `mac_vt.m`'s `UnbezelCasUniforms`.
    pub fn build(
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        color_space: WinColorSpace,
        hybrid_mask: Option<(u32, u32, u32)>,
        cas_sharpness: f32,
    ) -> HwResult<Self> {
        if width == 0
            || height == 0
            || width > MAX_D3D11_SURFACE_DIM
            || height > MAX_D3D11_SURFACE_DIM
        {
            return Err(HwError::InvalidInput(format!(
                "invalid D3D11 compose dimensions {width}x{height}"
            )));
        }
        let mode = match pixel_format {
            PixelFormat::Bgra8 => 0u32,
            PixelFormat::Nv12 => 1u32,
            PixelFormat::P010 => 2u32,
        };
        let (has_mask, mask_cols, mask_rows, tile_size) = match hybrid_mask {
            Some((cols, rows, tsz)) => {
                if cols == 0 || rows == 0 || tsz == 0 {
                    return Err(HwError::InvalidInput(format!(
                        "invalid hybrid mask parameters cols={cols} rows={rows} tile_size={tsz}"
                    )));
                }
                (1u32, cols, rows, tsz)
            }
            None => (0u32, 1u32, 1u32, 64u32),
        };
        let (c_y, c_rv, c_gu, c_gv, c_bu) = if mode == 0 {
            (0, 0, 0, 0, 0)
        } else {
            color_space.q10_coeffs()
        };
        let (y_off, inv_scale) = if mode == 2 || mode == 4 {
            (
                if color_space.is_full_range() {
                    0.0f32
                } else {
                    64.0f32
                },
                1.0f32 / (4096.0f32 * 255.0f32),
            )
        } else {
            (
                if color_space.is_full_range() {
                    0.0f32
                } else {
                    16.0f32
                },
                1.0f32 / (1024.0f32 * 255.0f32),
            )
        };
        Ok(Self {
            width,
            height,
            tile_size,
            mask_cols,
            mask_rows,
            mode,
            has_mask,
            reserved: 0,
            cas_sharpness: sanitize_cas_sharpness(cas_sharpness),
            y_off,
            c_y: c_y as f32,
            c_rv: c_rv as f32,
            c_gu: c_gu as f32,
            c_gv: c_gv as f32,
            c_bu: c_bu as f32,
            inv_scale,
        })
    }

    /// Returns `true` when Contrast-Adaptive Sharpening will actively run on video pixels.
    pub fn cas_applied(&self) -> bool {
        self.cas_sharpness > CAS_ACTIVE_EPSILON
    }
}

/// Computes `Dispatch(groups_x, groups_y, 1)` threadgroup counts for a `16x16x1` compute shader.
pub const fn compute_dispatch_groups(width: u32, height: u32) -> (u32, u32, u32) {
    (
        width.div_ceil(HYBRID_CAS_THREADGROUP_SIZE),
        height.div_ceil(HYBRID_CAS_THREADGROUP_SIZE),
        1,
    )
}

/// Converts a `0xRRGGBB` backdrop color hex into opaque `[r, g, b, 1.0]` linear/normalized floats.
pub fn backdrop_rgb_to_rgba_f32(backdrop_rgb: u32) -> [f32; 4] {
    let r = ((backdrop_rgb >> 16) & 0xFF) as f32 / 255.0;
    let g = ((backdrop_rgb >> 8) & 0xFF) as f32 / 255.0;
    let b = (backdrop_rgb & 0xFF) as f32 / 255.0;
    [r, g, b, 1.0]
}

/// Returns `true` when a Win32 / DXGI `HRESULT` indicates GPU device removal or TDR reset.
pub const fn is_device_lost_hresult(code: i32) -> bool {
    code == HRESULT_DXGI_ERROR_DEVICE_REMOVED || code == HRESULT_DXGI_ERROR_DEVICE_RESET
}

/// Computed physical-pixel layout for `DirectComposition` visual tree placement & clipping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WinPresentLayout {
    /// Sanitized DPI scale factor applied to logical UI rects (`0.5..=8.0`).
    pub backing_scale: f32,
    /// Physical stage clip rectangle `(left, top, right, bottom)` applied to the root visual.
    pub stage_clip: (f32, f32, f32, f32),
    /// Physical top-left offset of the opaque backdrop visual.
    pub backdrop_offset: (f32, f32),
    /// Scale transform applied to the `2x2` backdrop swapchain so it covers `stage_rect`.
    pub backdrop_scale: (f32, f32),
    /// Physical top-left offset of the zero-copy video visual.
    pub video_offset: (f32, f32),
    /// Scale transform mapping the `(src_w, src_h)` video swapchain onto `video_rect` in physical px.
    pub video_scale: (f32, f32),
    /// Native stream swapchain backbuffer dimensions `(src_w, src_h)`.
    pub swapchain_size: (u32, u32),
    /// Opaque `[r, g, b, 1.0]` backdrop clear color.
    pub backdrop_rgba: [f32; 4],
}

/// Size (in texels) of the tiny solid-color backdrop swapchain scaled across `stage_rect`.
pub const BACKDROP_SWAPCHAIN_DIM: u32 = 2;

/// Computes exact DPI-scaled `DirectComposition` offsets, scale transforms, clip bounds, and
/// swapchain sizing from logical `cpui` coordinates and native stream pixel dimensions.
pub fn compute_dcomp_layout(
    stage_rect: (f64, f64, f64, f64),
    video_rect: (f64, f64, f64, f64),
    backing_scale: f64,
    src_w: u32,
    src_h: u32,
    backdrop_rgb: u32,
) -> HwResult<WinPresentLayout> {
    if src_w == 0 || src_h == 0 || src_w > MAX_D3D11_SURFACE_DIM || src_h > MAX_D3D11_SURFACE_DIM {
        return Err(HwError::InvalidInput(format!(
            "invalid source surface dimensions {src_w}x{src_h} for DirectComposition"
        )));
    }
    let rects = [
        stage_rect.0,
        stage_rect.1,
        stage_rect.2,
        stage_rect.3,
        video_rect.0,
        video_rect.1,
        video_rect.2,
        video_rect.3,
    ];
    if rects.iter().any(|v| !v.is_finite()) {
        return Err(HwError::InvalidInput(
            "DirectComposition stage/video rect contains non-finite coordinates".to_owned(),
        ));
    }
    if stage_rect.2 <= 0.0 || stage_rect.3 <= 0.0 || video_rect.2 <= 0.0 || video_rect.3 <= 0.0 {
        return Err(HwError::InvalidInput(format!(
            "DirectComposition stage/video dimensions must be positive (stage={}x{}, video={}x{})",
            stage_rect.2, stage_rect.3, video_rect.2, video_rect.3
        )));
    }

    let scale = if backing_scale.is_finite() && backing_scale > 0.0 {
        backing_scale.clamp(0.5, 8.0)
    } else {
        1.0
    };

    let stage_x_px = (stage_rect.0 * scale).round() as f32;
    let stage_y_px = (stage_rect.1 * scale).round() as f32;
    let stage_w_px = (stage_rect.2 * scale).round().max(1.0) as f32;
    let stage_h_px = (stage_rect.3 * scale).round().max(1.0) as f32;

    let vid_x_px = (video_rect.0 * scale).round() as f32;
    let vid_y_px = (video_rect.1 * scale).round() as f32;
    let vid_w_px = (video_rect.2 * scale).round().max(1.0) as f32;
    let vid_h_px = (video_rect.3 * scale).round().max(1.0) as f32;

    let backdrop_dim = BACKDROP_SWAPCHAIN_DIM as f32;
    Ok(WinPresentLayout {
        backing_scale: scale as f32,
        stage_clip: (
            stage_x_px,
            stage_y_px,
            stage_x_px + stage_w_px,
            stage_y_px + stage_h_px,
        ),
        backdrop_offset: (stage_x_px, stage_y_px),
        backdrop_scale: (stage_w_px / backdrop_dim, stage_h_px / backdrop_dim),
        video_offset: (vid_x_px, vid_y_px),
        video_scale: (vid_w_px / (src_w as f32), vid_h_px / (src_h as f32)),
        swapchain_size: (src_w, src_h),
        backdrop_rgba: backdrop_rgb_to_rgba_f32(backdrop_rgb),
    })
}

/// Validates static structural invariants of [`HYBRID_CAS_HLSL_SOURCE`] so syntax, register
/// slots, CS_5_0-safe sampling (`SampleLevel`), and `mask == 0` preservation are checked on all
/// platforms (including macOS CI).
pub fn validate_hybrid_cas_hlsl(source: &str) -> Result<(), String> {
    let required_tokens = [
        "cbuffer CasUniforms : register(b0)",
        "Texture2D<float4> plane0 : register(t0)",
        "Texture2D<float4> plane1 : register(t1)",
        "Texture2D<float4> lossless_tex : register(t2)",
        "Texture2D<uint> mask_tex : register(t3)",
        "RWTexture2D<unorm float4> out_tex : register(u0)",
        "SamplerState uv_linear : register(s0)",
        "SamplerState uv_point : register(s1)",
        "[numthreads(16, 16, 1)]",
        "void unbezel_hybrid_cas_compose(uint3 gid : SV_DispatchThreadID)",
        "if (m == 0u)",
        "out_tex[gid.xy] = lossless_tex.Load(int3(gid.xy, 0));",
        "SampleLevel(uv_linear",
        "SampleLevel(uv_point",
        "cas_sharpness > 0.001f",
        "lerp(8.0f, 5.0f, saturate(cas_sharpness))",
    ];
    for token in required_tokens {
        if !source.contains(token) {
            return Err(format!(
                "HLSL compute shader missing required token: `{token}`"
            ));
        }
    }
    // Compute shaders (`cs_5_0`) forbid implicit-derivative `.Sample(` calls.
    if source.contains(".Sample(") {
        return Err(
            "HLSL compute shader uses illegal `.Sample(` (must use `.SampleLevel` in cs_5_0)"
                .to_owned(),
        );
    }
    // Verify balanced `{}` and `()`.
    let mut brace_depth = 0i32;
    let mut paren_depth = 0i32;
    for ch in source.chars() {
        match ch {
            '{' => brace_depth += 1,
            '}' => {
                brace_depth -= 1;
                if brace_depth < 0 {
                    return Err("unmatched `}` in HLSL compute shader".to_owned());
                }
            }
            '(' => paren_depth += 1,
            ')' => {
                paren_depth -= 1;
                if paren_depth < 0 {
                    return Err("unmatched `)` in HLSL compute shader".to_owned());
                }
            }
            _ => {}
        }
    }
    if brace_depth != 0 {
        return Err(format!(
            "unbalanced braces in HLSL compute shader (depth={brace_depth})"
        ));
    }
    if paren_depth != 0 {
        return Err(format!(
            "unbalanced parentheses in HLSL compute shader (depth={paren_depth})"
        ));
    }
    Ok(())
}

/// Lifecycle phase of [`WinHostLifecycleState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WinHostPhase {
    /// No `DirectComposition` target attached to any `HWND`.
    #[default]
    Detached,
    /// Attached to an `HWND`, visual tree hidden (root cleared).
    AttachedHidden,
    /// Attached to an `HWND` and actively displaying a GPU swapchain frame.
    AttachedVisible,
    /// D3D11 / `DirectComposition` device lost (`DXGI_ERROR_DEVICE_REMOVED` / `RESET`).
    DeviceLost,
}

/// Action decided by [`WinHostLifecycleState::on_device_lost`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceRecoveryAction {
    /// Tear down device-dependent COM resources and rebuild D3D11 + `DirectComposition` once.
    RebuildDevice,
    /// Recovery budget exhausted; detach and let caller fall back cleanly to CPU RGBA.
    FallbackToCpu,
}

/// Pure-Rust deterministic lifecycle state machine governing `WinVideoLayerHost` attachment,
/// resize, DPI scaling, backdrop caching, hide/detach, and device-lost recovery.
#[derive(Debug, Clone, PartialEq)]
pub struct WinHostLifecycleState {
    pub phase: WinHostPhase,
    pub attached_hwnd: Option<isize>,
    pub adapter_luid: u64,
    pub swapchain_size: (u32, u32),
    pub last_backdrop_rgb: Option<u32>,
    pub last_layout: Option<WinPresentLayout>,
    /// Last presented `(surface_seq, cas_sharpness_bits)` for pure-video present deduplication.
    pub last_presented_key: Option<(u64, u32)>,
    pub consecutive_device_lost: u32,
    pub hybrid_cas_enabled: bool,
    pub cas_sharpness: f32,
    pub presented_frames: u64,
}

impl Default for WinHostLifecycleState {
    fn default() -> Self {
        Self {
            phase: WinHostPhase::Detached,
            attached_hwnd: None,
            adapter_luid: 0,
            swapchain_size: (0, 0),
            last_backdrop_rgb: None,
            last_layout: None,
            last_presented_key: None,
            consecutive_device_lost: 0,
            hybrid_cas_enabled: true,
            cas_sharpness: 0.0,
            presented_frames: 0,
        }
    }
}

impl WinHostLifecycleState {
    /// Returns `true` when `IDCompositionTarget` must be (re)created for `hwnd`.
    pub fn needs_target_rebind(&self, hwnd: isize) -> bool {
        self.phase == WinHostPhase::Detached
            || self.phase == WinHostPhase::DeviceLost
            || self.attached_hwnd != Some(hwnd)
    }

    /// Returns `true` when the video swapchain must be created or resized for `(src_w, src_h)`.
    pub const fn needs_swapchain_resize(&self, src_w: u32, src_h: u32) -> bool {
        self.swapchain_size.0 != src_w || self.swapchain_size.1 != src_h
    }

    /// Returns `true` when a surface from `surface_luid` requires switching D3D11 adapters.
    pub const fn needs_adapter_rebind(&self, surface_luid: u64) -> bool {
        surface_luid != 0 && self.adapter_luid != 0 && self.adapter_luid != surface_luid
    }

    /// Returns `true` when the 2×2 backdrop swapchain needs a fresh solid-color clear.
    pub fn needs_backdrop_clear(&self, backdrop_rgb: u32) -> bool {
        self.last_backdrop_rgb != Some(backdrop_rgb)
    }

    /// Returns `true` when visual offset/scale/clip transforms need updating.
    pub fn needs_layout_update(&self, layout: &WinPresentLayout) -> bool {
        self.phase != WinHostPhase::AttachedVisible || self.last_layout.as_ref() != Some(layout)
    }

    /// Returns `true` when the exact same surface instance (`surface_seq`) and CAS sharpness are
    /// already presented on an attached, visible swapchain of matching size, so redundant compute
    /// dispatch and `IDXGISwapChain1::Present` can be skipped on unchanged UI repaints.
    ///
    /// Hybrid overlay frames (`has_hybrid_overlay == true`) are never deduplicated because
    /// caller-supplied `lossless_rgba` / `tile_mask_r8` slices can change for the same surface.
    pub fn can_skip_surface_present(
        &self,
        hwnd: isize,
        layout: &WinPresentLayout,
        surface_seq: u64,
        cas_sharpness: f32,
        has_hybrid_overlay: bool,
    ) -> bool {
        !has_hybrid_overlay
            && self.phase == WinHostPhase::AttachedVisible
            && !self.needs_target_rebind(hwnd)
            && !self.needs_swapchain_resize(layout.swapchain_size.0, layout.swapchain_size.1)
            && self.last_presented_key == Some((surface_seq, cas_sharpness.to_bits()))
    }

    /// Records a successful GPU sync (and optional composition + `Present` + `Commit`).
    pub fn record_presented(
        &mut self,
        hwnd: isize,
        adapter_luid: u64,
        layout: WinPresentLayout,
        backdrop_rgb: u32,
        surface_key: Option<(u64, u32)>,
        did_present_frame: bool,
    ) {
        self.phase = WinHostPhase::AttachedVisible;
        self.attached_hwnd = Some(hwnd);
        if adapter_luid != 0 {
            self.adapter_luid = adapter_luid;
        }
        self.swapchain_size = layout.swapchain_size;
        self.last_backdrop_rgb = Some(backdrop_rgb);
        self.last_layout = Some(layout);
        self.last_presented_key = surface_key;
        self.consecutive_device_lost = 0;
        if did_present_frame {
            self.presented_frames = self.presented_frames.saturating_add(1);
        }
    }

    /// Transitions to hidden while preserving the D3D11 device & target attachment for instant resume.
    pub fn on_hide(&mut self) {
        if self.phase == WinHostPhase::AttachedVisible {
            self.phase = WinHostPhase::AttachedHidden;
        }
        self.last_layout = None;
        self.last_presented_key = None;
    }

    /// Transitions to fully detached (target & visual root released).
    pub fn on_detach(&mut self) {
        self.phase = WinHostPhase::Detached;
        self.attached_hwnd = None;
        self.last_layout = None;
        self.last_backdrop_rgb = None;
        self.last_presented_key = None;
        self.swapchain_size = (0, 0);
    }

    /// Records a `DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET` event and decides whether
    /// to attempt device rebuild or fall back to CPU presentation.
    pub fn on_device_lost(&mut self) -> DeviceRecoveryAction {
        self.phase = WinHostPhase::DeviceLost;
        self.attached_hwnd = None;
        self.swapchain_size = (0, 0);
        self.last_backdrop_rgb = None;
        self.last_layout = None;
        self.last_presented_key = None;
        self.consecutive_device_lost = self.consecutive_device_lost.saturating_add(1);
        if self.consecutive_device_lost <= MAX_CONSECUTIVE_DEVICE_LOST_RECOVERIES {
            DeviceRecoveryAction::RebuildDevice
        } else {
            DeviceRecoveryAction::FallbackToCpu
        }
    }

    /// Effective CAS sharpness passed to the compute shader (`0.0` when hybrid CAS is disabled).
    pub fn effective_cas_sharpness(&self, override_sharpness: Option<f32>) -> f32 {
        if !self.hybrid_cas_enabled {
            return 0.0;
        }
        sanitize_cas_sharpness(override_sharpness.unwrap_or(self.cas_sharpness))
    }
}

/// Pure-Rust reference evaluator mirroring [`HYBRID_CAS_HLSL_SOURCE`] for cross-platform unit tests.
///
/// Proves exact mathematical parity with `mac_vt.m`:
/// - `mask == 0` outputs `lossless_rgba` bit-exact with 0 error.
/// - `mask != 0` runs BT.709/BT.2020/BT.601 YUV->RGB + optional `FidelityFX` CAS sharpening.
#[cfg(test)]
pub(crate) fn eval_hybrid_cas_frame_ref(
    video_rgb: &[[f32; 3]],
    width: u32,
    height: u32,
    hybrid: Option<HybridOverlayInput<'_>>,
    cas_sharpness: f32,
) -> HwResult<Vec<[u8; 4]>> {
    let img_w = width as usize;
    let img_h = height as usize;
    if img_w == 0 || img_h == 0 || video_rgb.len() < img_w.saturating_mul(img_h) {
        return Err(HwError::InvalidInput(
            "invalid reference frame dimensions".to_owned(),
        ));
    }
    if let Some(ov) = hybrid {
        let _ = ov.validate_and_count(width, height)?;
    }
    let sharp = sanitize_cas_sharpness(cas_sharpness);
    let mut out = vec![[0u8; 4]; img_w * img_h];
    let sample = |px: usize, py: usize| -> [f32; 3] {
        video_rgb[py.min(img_h - 1) * img_w + px.min(img_w - 1)]
    };

    for py in 0..img_h {
        for px in 0..img_w {
            let idx = py * img_w + px;
            if let Some(ov) = hybrid {
                let tx = (px / ov.tile_size as usize).min(ov.mask_cols as usize - 1);
                let ty = (py / ov.tile_size as usize).min(ov.mask_rows as usize - 1);
                let mask_val = ov.tile_mask_r8[ty * ov.mask_cols as usize + tx];
                if mask_val == 0 {
                    let off = idx * 4;
                    out[idx] = [
                        ov.lossless_rgba[off],
                        ov.lossless_rgba[off + 1],
                        ov.lossless_rgba[off + 2],
                        ov.lossless_rgba[off + 3],
                    ];
                    continue;
                }
            }
            let mut center = sample(px, py);
            if sharp > CAS_ACTIVE_EPSILON {
                let xm = px.saturating_sub(1);
                let xp = (px + 1).min(img_w - 1);
                let ym = py.saturating_sub(1);
                let yp = (py + 1).min(img_h - 1);
                let north = sample(px, ym);
                let south = sample(px, yp);
                let west = sample(xm, py);
                let east = sample(xp, py);
                let peak = -1.0f32 / (8.0f32 + (5.0f32 - 8.0f32) * sharp);
                for ch in 0..3 {
                    let mn = center[ch].min(north[ch].min(south[ch]).min(west[ch].min(east[ch])));
                    let mx = center[ch].max(north[ch].max(south[ch]).max(west[ch].max(east[ch])));
                    let amp = (mn.min(1.0 - mx) / mx.max(1e-4)).clamp(0.0, 1.0).sqrt();
                    let wt = amp * peak;
                    center[ch] = ((center[ch]
                        + wt * (north[ch] + south[ch] + west[ch] + east[ch]))
                        / (1.0 + 4.0 * wt))
                        .clamp(0.0, 1.0);
                }
            }
            out[idx] = [
                (center[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (center[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (center[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                255,
            ];
        }
    }
    Ok(out)
}

/// Evaluates the exact Q10 YUV->RGB shader equation for a single pixel (`NV12` or `P010`).
#[cfg(test)]
pub(crate) fn eval_yuv_pixel_ref(
    y_norm: f32,
    u_norm: f32,
    v_norm: f32,
    uniforms: &WinCasUniforms,
) -> [f32; 3] {
    let (yv, uu, vv) = if uniforms.mode == 2 || uniforms.mode == 4 {
        let s10 = 65_535.0f32 / 64.0f32;
        (
            y_norm * s10 - uniforms.y_off,
            u_norm * s10 - 512.0,
            v_norm * s10 - 512.0,
        )
    } else {
        (
            y_norm * 255.0 - uniforms.y_off,
            u_norm * 255.0 - 128.0,
            v_norm * 255.0 - 128.0,
        )
    };
    let ys = uniforms.c_y * yv;
    let r = ((ys + uniforms.c_rv * vv) * uniforms.inv_scale).clamp(0.0, 1.0);
    let g = ((ys + uniforms.c_gu * uu + uniforms.c_gv * vv) * uniforms.inv_scale).clamp(0.0, 1.0);
    let b = ((ys + uniforms.c_bu * uu) * uniforms.inv_scale).clamp(0.0, 1.0);
    [r, g, b]
}

// ============================================================================
// Private Windows FFI Submodule (all `unsafe` COM/Win32/D3D11/DComp confined here)
// ============================================================================

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod ffi {
    use std::ffi::c_void;
    use std::mem::{ManuallyDrop, size_of};
    use std::slice;
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};
    use std::time::Instant;

    use windows::Win32::Foundation::{HANDLE, HMODULE, HWND, RECT};
    use windows::Win32::Graphics::Direct3D::Fxc::{
        D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile,
    };
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_11_1, D3D_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
        D3D11_BIND_UNORDERED_ACCESS, D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_FLOAT32_MAX,
        D3D11_FORMAT_SUPPORT_TYPED_UNORDERED_ACCESS_VIEW, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
        D3D11_RESOURCE_MISC_SHARED, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
        D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
        D3D11_TEX2D_UAV, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE_ADDRESS_CLAMP,
        D3D11_TEXTURE2D_DESC, D3D11_UAV_DIMENSION_TEXTURE2D, D3D11_UNORDERED_ACCESS_VIEW_DESC,
        D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
        D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
        D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
        D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Buffer, ID3D11ComputeShader,
        ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11RenderTargetView,
        ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView,
        ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
        ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
        ID3D11VideoProcessorOutputView,
    };
    use windows::Win32::Graphics::DirectComposition::{
        DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR, DCOMPOSITION_BORDER_MODE_HARD,
        DCompositionCreateDevice, IDCompositionDevice, IDCompositionRectangleClip,
        IDCompositionScaleTransform, IDCompositionTarget, IDCompositionVisual,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED,
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
        DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_R8_UINT, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
        DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM, DXGI_RATIONAL,
        DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
        DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
        DXGI_USAGE_UNORDERED_ACCESS, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
        IDXGIFactory2, IDXGIResource, IDXGISwapChain1,
    };
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows_core::{Interface, s};

    use super::{
        BACKDROP_SWAPCHAIN_DIM, CAS_ACTIVE_EPSILON, HYBRID_CAS_HLSL_SOURCE, HybridOverlayInput,
        WinCasUniforms, WinColorSpace, WinPresentLayout, compute_dispatch_groups,
        is_device_lost_hresult,
    };
    use crate::error::{HwError, HwResult};
    use crate::types::{FrameSurface, GpuComposeTiming, PixelFormat};
    use crate::win::WinDxgiSurface;

    fn map_win_err(ctx: &str, err: &windows_core::Error) -> HwError {
        HwError::Backend {
            code: err.code().0,
            message: format!("{ctx}: {err}"),
        }
    }

    fn pack_luid(high: i32, low: u32) -> u64 {
        (u64::from(high as u32) << 32) | u64::from(low)
    }

    /// Per-thread COM MTA guard matching `win.rs` so `CoUninitialize` always runs on the exact
    /// thread that called `CoInitializeEx`.
    struct PresentComGuard {
        should_uninit: bool,
    }

    impl PresentComGuard {
        fn init() -> Self {
            // SAFETY: Standard per-thread COM MTA initialization; `RPC_E_CHANGED_MODE` is
            // tolerated when UI thread already initialized STA (`should_uninit = false`).
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            Self {
                should_uninit: hr.is_ok(),
            }
        }
    }

    impl Drop for PresentComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: Balances `CoInitializeEx` on this exact thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    thread_local! {
        static PRESENT_COM: PresentComGuard = PresentComGuard::init();
    }

    pub(super) fn ensure_com_initialized() {
        PRESENT_COM.with(|_| {});
    }

    /// Compiles [`HYBRID_CAS_HLSL_SOURCE`] once per process into DXBC bytecode via `D3DCompile`.
    fn compile_hybrid_cas_dxbc() -> HwResult<&'static [u8]> {
        static CACHED_DXBC: OnceLock<Result<Vec<u8>, String>> = OnceLock::new();
        let res = CACHED_DXBC.get_or_init(|| {
            let src = HYBRID_CAS_HLSL_SOURCE.as_bytes();
            let mut code_blob: Option<ID3DBlob> = None;
            let mut err_blob: Option<ID3DBlob> = None;
            let flags = D3DCOMPILE_OPTIMIZATION_LEVEL3 | D3DCOMPILE_ENABLE_STRICTNESS;
            // SAFETY: `src` is a valid UTF-8 HLSL byte slice; entry point & target are NUL-terminated
            // ASCII literals; output blob pointers are valid stack locals.
            let compile_res = unsafe {
                D3DCompile(
                    src.as_ptr().cast::<c_void>(),
                    src.len(),
                    s!("unbezel_hybrid_cas.hlsl"),
                    None,
                    None,
                    s!("unbezel_hybrid_cas_compose"),
                    s!("cs_5_0"),
                    flags,
                    0,
                    &raw mut code_blob,
                    Some(&raw mut err_blob),
                )
            };
            if let Err(err) = compile_res {
                let diag = err_blob
                    .as_ref()
                    .and_then(|blob| {
                        // SAFETY: Valid `ID3DBlob` returned by `D3DCompile`.
                        let ptr = unsafe { blob.GetBufferPointer() };
                        let len = unsafe { blob.GetBufferSize() };
                        if ptr.is_null() || len == 0 {
                            None
                        } else {
                            let bytes = unsafe { slice::from_raw_parts(ptr.cast::<u8>(), len) };
                            Some(
                                String::from_utf8_lossy(bytes)
                                    .trim_end_matches('\0')
                                    .trim()
                                    .to_owned(),
                            )
                        }
                    })
                    .unwrap_or_default();
                return Err(if diag.is_empty() {
                    format!("D3DCompile failed: {err}")
                } else {
                    format!("D3DCompile failed ({err}): {diag}")
                });
            }
            let Some(blob) = code_blob else {
                return Err("D3DCompile succeeded without returning shader bytecode".to_owned());
            };
            // SAFETY: Valid `ID3DBlob` returned by `D3DCompile`.
            let ptr = unsafe { blob.GetBufferPointer() };
            let len = unsafe { blob.GetBufferSize() };
            if ptr.is_null() || len == 0 {
                return Err("D3DCompile returned empty bytecode blob".to_owned());
            }
            let bytes = unsafe { slice::from_raw_parts(ptr.cast::<u8>(), len) };
            Ok(bytes.to_vec())
        });
        match res {
            Ok(bytes) => Ok(bytes.as_slice()),
            Err(msg) => Err(HwError::Surface(msg.clone())),
        }
    }

    pub(super) struct D3d11DeviceBundle {
        pub(super) device: ID3D11Device,
        pub(super) context: Arc<Mutex<ID3D11DeviceContext>>,
        pub(super) adapter_luid: u64,
        pub(super) adapter_name: String,
    }

    fn find_adapter_by_luid(target_luid: u64) -> Option<IDXGIAdapter> {
        // SAFETY: Standard DXGI factory creation.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
        for idx in 0..16u32 {
            // SAFETY: Enumerates system DXGI adapters until `DXGI_ERROR_NOT_FOUND`.
            let Ok(adapter1): windows_core::Result<IDXGIAdapter1> =
                (unsafe { factory.EnumAdapters1(idx) })
            else {
                break;
            };
            // SAFETY: Read-only adapter descriptor query.
            if let Ok(desc) = unsafe { adapter1.GetDesc1() }
                && pack_luid(desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart) == target_luid
            {
                return adapter1.cast::<IDXGIAdapter>().ok();
            }
        }
        None
    }

    pub(super) fn create_d3d11_device_bundle(
        preferred_luid: Option<u64>,
    ) -> HwResult<D3d11DeviceBundle> {
        ensure_com_initialized();
        let adapter = preferred_luid
            .filter(|&l| l != 0)
            .and_then(find_adapter_by_luid);
        let driver_type = if adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;

        // SAFETY: Valid D3D11 hardware device creation parameters and output pointers.
        let primary = unsafe {
            D3D11CreateDevice(
                adapter.as_ref(),
                driver_type,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                Some(&raw mut context),
            )
        };
        if primary.is_err() {
            // SAFETY: Fallback without `VIDEO_SUPPORT` on adapters that reject it.
            unsafe {
                D3D11CreateDevice(
                    adapter.as_ref(),
                    driver_type,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&raw mut device),
                    None,
                    Some(&raw mut context),
                )
            }
            .map_err(|e| map_win_err("D3D11CreateDevice (presenter) failed", &e))?;
        }
        let device = device.ok_or_else(|| {
            HwError::Surface("D3D11CreateDevice returned null device for presenter".to_owned())
        })?;
        let context = context.ok_or_else(|| {
            HwError::Surface("D3D11CreateDevice returned null context for presenter".to_owned())
        })?;

        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            // SAFETY: Valid `ID3D11Multithread` interface on newly created D3D11 device.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let dxgi_dev: IDXGIDevice = device
            .cast()
            .map_err(|e| map_win_err("presenter ID3D11Device -> IDXGIDevice", &e))?;
        // SAFETY: Valid `IDXGIDevice`.
        let dxgi_adapter = unsafe { dxgi_dev.GetAdapter() }
            .map_err(|e| map_win_err("presenter IDXGIDevice::GetAdapter", &e))?;
        // SAFETY: Valid `IDXGIAdapter`.
        let desc = unsafe { dxgi_adapter.GetDesc() }
            .map_err(|e| map_win_err("presenter IDXGIAdapter::GetDesc", &e))?;
        let adapter_luid = pack_luid(desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart);
        let name_len = desc
            .Description
            .iter()
            .position(|&u| u == 0)
            .unwrap_or(desc.Description.len());
        let adapter_name = String::from_utf16_lossy(&desc.Description[..name_len]);

        Ok(D3d11DeviceBundle {
            device,
            context: Arc::new(Mutex::new(context)),
            adapter_luid,
            adapter_name,
        })
    }

    fn create_srv_2d(
        device: &ID3D11Device,
        tex: &ID3D11Texture2D,
        format: DXGI_FORMAT,
    ) -> HwResult<ID3D11ShaderResourceView> {
        let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        // SAFETY: Valid texture and SRV descriptor on `device`.
        unsafe { device.CreateShaderResourceView(tex, Some(&raw const desc), Some(&raw mut srv)) }
            .map_err(|e| map_win_err("CreateShaderResourceView failed", &e))?;
        srv.ok_or_else(|| HwError::Surface("CreateShaderResourceView returned null".to_owned()))
    }

    fn create_uav_2d(
        device: &ID3D11Device,
        tex: &ID3D11Texture2D,
        format: DXGI_FORMAT,
    ) -> HwResult<ID3D11UnorderedAccessView> {
        let desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: format,
            ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
            },
        };
        let mut uav: Option<ID3D11UnorderedAccessView> = None;
        // SAFETY: Valid texture and UAV descriptor on `device`.
        unsafe { device.CreateUnorderedAccessView(tex, Some(&raw const desc), Some(&raw mut uav)) }
            .map_err(|e| map_win_err("CreateUnorderedAccessView failed", &e))?;
        uav.ok_or_else(|| HwError::Surface("CreateUnorderedAccessView returned null".to_owned()))
    }

    fn create_default_tex2d(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        bind_flags: u32,
        misc_flags: u32,
    ) -> HwResult<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind_flags,
            CPUAccessFlags: 0,
            MiscFlags: misc_flags,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        // SAFETY: Valid `D3D11_TEXTURE2D_DESC` on `device`.
        unsafe { device.CreateTexture2D(&raw const desc, None, Some(&raw mut tex)) }
            .map_err(|e| map_win_err("CreateTexture2D failed", &e))?;
        tex.ok_or_else(|| HwError::Surface("CreateTexture2D returned null".to_owned()))
    }

    /// Cached GPU-only `ID3D11VideoProcessor` fallback for rare `NV12`/`P010` input textures that
    /// were created without `D3D11_BIND_SHADER_RESOURCE`.
    struct VideoProcessorBlitFallback {
        // Drop order: views/textures -> processor -> enumerator -> video ctx/dev.
        output_srv: ID3D11ShaderResourceView,
        output_view: ID3D11VideoProcessorOutputView,
        _output_tex: ID3D11Texture2D,
        processor: ID3D11VideoProcessor,
        enumerator: ID3D11VideoProcessorEnumerator,
        video_ctx: ID3D11VideoContext,
        video_device: ID3D11VideoDevice,
        width: u32,
        height: u32,
        color_space: WinColorSpace,
    }

    // SAFETY: Protected by `ComposerInner` mutex; D3D11 COM interfaces are free-threaded.
    unsafe impl Send for VideoProcessorBlitFallback {}

    impl VideoProcessorBlitFallback {
        fn configure_color_space(
            video_ctx: &ID3D11VideoContext,
            processor: &ID3D11VideoProcessor,
            color_space: WinColorSpace,
        ) {
            let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: color_space.d3d11_vp_input_color_space_bitfield(),
            };
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
            // SAFETY: Valid video context, processor, and color space descriptors.
            unsafe {
                video_ctx.VideoProcessorSetStreamColorSpace(processor, 0, &raw const in_cs);
                video_ctx.VideoProcessorSetOutputColorSpace(processor, &raw const out_cs);
                if let Ok(video_ctx1) = video_ctx.cast::<ID3D11VideoContext1>() {
                    let dxgi_in_cs = match color_space {
                        WinColorSpace::Bt709Studio => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                        WinColorSpace::Bt709Full => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
                        WinColorSpace::Bt2020Studio => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020,
                        WinColorSpace::Bt2020Full => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020,
                        WinColorSpace::Bt601Studio => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
                        WinColorSpace::Bt601Full => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
                    };
                    video_ctx1.VideoProcessorSetStreamColorSpace1(processor, 0, dxgi_in_cs);
                    video_ctx1.VideoProcessorSetOutputColorSpace1(
                        processor,
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    );
                }
            }
        }

        fn new(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            width: u32,
            height: u32,
            color_space: WinColorSpace,
        ) -> HwResult<Self> {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| map_win_err("VP fallback ID3D11Device -> ID3D11VideoDevice", &e))?;
            let video_ctx: ID3D11VideoContext = context.cast().map_err(|e| {
                map_win_err("VP fallback ID3D11DeviceContext -> ID3D11VideoContext", &e)
            })?;
            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: width,
                InputHeight: height,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            // SAFETY: Valid content descriptor.
            let enumerator =
                unsafe { video_device.CreateVideoProcessorEnumerator(&raw const content_desc) }
                    .map_err(|e| map_win_err("VP fallback CreateVideoProcessorEnumerator", &e))?;
            // SAFETY: Valid enumerator index 0.
            let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
                .map_err(|e| map_win_err("VP fallback CreateVideoProcessor", &e))?;

            Self::configure_color_space(&video_ctx, &processor, color_space);
            let rect = RECT {
                left: 0,
                top: 0,
                right: width.cast_signed(),
                bottom: height.cast_signed(),
            };
            // SAFETY: Valid rectangles; disables driver auto-processing.
            unsafe {
                video_ctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
                video_ctx.VideoProcessorSetStreamSourceRect(
                    &processor,
                    0,
                    true,
                    Some(&raw const rect),
                );
                video_ctx.VideoProcessorSetStreamDestRect(
                    &processor,
                    0,
                    true,
                    Some(&raw const rect),
                );
                video_ctx.VideoProcessorSetOutputTargetRect(
                    &processor,
                    true,
                    Some(&raw const rect),
                );
            }

            let output_tex = create_default_tex2d(
                device,
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                0,
            )?;
            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut ov: Option<ID3D11VideoProcessorOutputView> = None;
            // SAFETY: Valid output texture and descriptor.
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &output_tex,
                    &enumerator,
                    &raw const ov_desc,
                    Some(&raw mut ov),
                )
            }
            .map_err(|e| map_win_err("VP fallback CreateVideoProcessorOutputView", &e))?;
            let output_view =
                ov.ok_or_else(|| HwError::Surface("VP fallback output view null".to_owned()))?;
            let output_srv = create_srv_2d(device, &output_tex, DXGI_FORMAT_B8G8R8A8_UNORM)?;

            Ok(Self {
                output_srv,
                output_view,
                _output_tex: output_tex,
                processor,
                enumerator,
                video_ctx,
                video_device,
                width,
                height,
                color_space,
            })
        }

        fn convert_to_bgra_srv(
            &self,
            src_tex: &ID3D11Texture2D,
        ) -> HwResult<ID3D11ShaderResourceView> {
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
            // SAFETY: Valid source texture and enumerator.
            unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    src_tex,
                    &self.enumerator,
                    &raw const iv_desc,
                    Some(&raw mut iv),
                )
            }
            .map_err(|e| map_win_err("VP fallback CreateVideoProcessorInputView", &e))?;
            let iv =
                iv.ok_or_else(|| HwError::Surface("VP fallback input view null".to_owned()))?;

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(iv)),
                ..D3D11_VIDEO_PROCESSOR_STREAM::default()
            };
            // SAFETY: Caller holds immediate context mutex; `ManuallyDrop::take` always releases COM ref.
            let blt_res = unsafe {
                self.video_ctx.VideoProcessorBlt(
                    &self.processor,
                    &self.output_view,
                    0,
                    slice::from_ref(&stream),
                )
            };
            let _ = unsafe { ManuallyDrop::take(&mut stream.pInputSurface) };
            blt_res.map_err(|e| map_win_err("VP fallback VideoProcessorBlt", &e))?;
            Ok(self.output_srv.clone())
        }
    }

    struct RingOutputSlot {
        uav: ID3D11UnorderedAccessView,
        texture: ID3D11Texture2D,
        shared_handle: usize,
        width: u32,
        height: u32,
        token: Arc<()>,
    }

    struct ComposerScratch {
        // Cached GPU resources (dropped before device in `ComposerInner`).
        lossless_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,
        mask_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,
        bgra_copy_tex: Option<(
            u32,
            u32,
            DXGI_FORMAT,
            ID3D11Texture2D,
            ID3D11ShaderResourceView,
        )>,
        vp_fallback: Option<VideoProcessorBlitFallback>,
        out_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11UnorderedAccessView)>,
        staging_tex: Option<(u32, u32, ID3D11Texture2D)>,
        out_ring: Vec<RingOutputSlot>,
    }

    // SAFETY: Serialized exclusively via `ComposerInner::scratch` mutex.
    unsafe impl Send for ComposerScratch {}

    /// Owns compiled D3D11 compute shader pipeline and reusable scratch/output GPU textures.
    pub(super) struct ComposerInner {
        // Drop order: scratch & pipeline resources BEFORE context and device.
        scratch: Mutex<ComposerScratch>,
        dummy_r8u_srv: ID3D11ShaderResourceView,
        _dummy_r8u_tex: ID3D11Texture2D,
        dummy_rgba_srv: ID3D11ShaderResourceView,
        _dummy_rgba_tex: ID3D11Texture2D,
        sampler_point: ID3D11SamplerState,
        sampler_linear: ID3D11SamplerState,
        cbuffer: ID3D11Buffer,
        compute_shader: ID3D11ComputeShader,
        context: Arc<Mutex<ID3D11DeviceContext>>,
        device: ID3D11Device,
        adapter_luid: u64,
        adapter_name: String,
    }

    // SAFETY: D3D11 devices, shaders, samplers, and views are free-threaded; all context & scratch
    // mutations are strictly serialized by mutexes (lock order: `scratch` before `context`).
    unsafe impl Send for ComposerInner {}
    // SAFETY: Same invariant.
    unsafe impl Sync for ComposerInner {}

    impl ComposerInner {
        #[allow(clippy::too_many_lines)]
        pub(super) fn from_bundle(bundle: D3d11DeviceBundle) -> HwResult<Self> {
            let dxbc = compile_hybrid_cas_dxbc()?;
            let mut cs: Option<ID3D11ComputeShader> = None;
            // SAFETY: `dxbc` is valid compiled CS_5_0 bytecode; `device` is live.
            unsafe {
                bundle
                    .device
                    .CreateComputeShader(dxbc, None, Some(&raw mut cs))
            }
            .map_err(|e| map_win_err("CreateComputeShader (hybrid CAS) failed", &e))?;
            let compute_shader = cs.ok_or_else(|| {
                HwError::Surface("CreateComputeShader returned null shader".to_owned())
            })?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: size_of::<WinCasUniforms>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cbuffer: Option<ID3D11Buffer> = None;
            // SAFETY: Valid 64-byte constant buffer descriptor.
            unsafe {
                bundle
                    .device
                    .CreateBuffer(&raw const cb_desc, None, Some(&raw mut cbuffer))
            }
            .map_err(|e| map_win_err("CreateBuffer (CasUniforms) failed", &e))?;
            let cbuffer = cbuffer.ok_or_else(|| {
                HwError::Surface("CreateBuffer returned null constant buffer".to_owned())
            })?;

            let linear_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: D3D11_FLOAT32_MAX,
            };
            let mut sampler_linear: Option<ID3D11SamplerState> = None;
            // SAFETY: Valid sampler descriptor.
            unsafe {
                bundle
                    .device
                    .CreateSamplerState(&raw const linear_desc, Some(&raw mut sampler_linear))
            }
            .map_err(|e| map_win_err("CreateSamplerState (linear) failed", &e))?;
            let sampler_linear = sampler_linear
                .ok_or_else(|| HwError::Surface("linear sampler returned null".to_owned()))?;

            let point_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                ..linear_desc
            };
            let mut sampler_point: Option<ID3D11SamplerState> = None;
            // SAFETY: Valid sampler descriptor.
            unsafe {
                bundle
                    .device
                    .CreateSamplerState(&raw const point_desc, Some(&raw mut sampler_point))
            }
            .map_err(|e| map_win_err("CreateSamplerState (point) failed", &e))?;
            let sampler_point = sampler_point
                .ok_or_else(|| HwError::Surface("point sampler returned null".to_owned()))?;

            let dummy_rgba_tex = create_default_tex2d(
                &bundle.device,
                1,
                1,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
                0,
            )?;
            let dummy_rgba_srv =
                create_srv_2d(&bundle.device, &dummy_rgba_tex, DXGI_FORMAT_R8G8B8A8_UNORM)?;

            let dummy_r8u_tex = create_default_tex2d(
                &bundle.device,
                1,
                1,
                DXGI_FORMAT_R8_UINT,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
                0,
            )?;
            let dummy_r8u_srv = create_srv_2d(&bundle.device, &dummy_r8u_tex, DXGI_FORMAT_R8_UINT)?;

            Ok(Self {
                scratch: Mutex::new(ComposerScratch {
                    lossless_tex: None,
                    mask_tex: None,
                    bgra_copy_tex: None,
                    vp_fallback: None,
                    out_tex: None,
                    staging_tex: None,
                    out_ring: Vec::with_capacity(4),
                }),
                dummy_r8u_srv,
                _dummy_r8u_tex: dummy_r8u_tex,
                dummy_rgba_srv,
                _dummy_rgba_tex: dummy_rgba_tex,
                sampler_point,
                sampler_linear,
                cbuffer,
                compute_shader,
                context: bundle.context,
                device: bundle.device,
                adapter_luid: bundle.adapter_luid,
                adapter_name: bundle.adapter_name,
            })
        }

        pub(super) fn device_name(&self) -> &str {
            &self.adapter_name
        }

        pub(super) fn device(&self) -> &ID3D11Device {
            &self.device
        }

        pub(super) fn context(&self) -> &Arc<Mutex<ID3D11DeviceContext>> {
            &self.context
        }

        pub(super) const fn adapter_luid(&self) -> u64 {
            self.adapter_luid
        }

        pub(super) fn flush(&self) {
            let mut scratch = self.scratch.lock().unwrap_or_else(PoisonError::into_inner);
            scratch.lossless_tex = None;
            scratch.mask_tex = None;
            scratch.bgra_copy_tex = None;
            scratch.vp_fallback = None;
            scratch.out_tex = None;
            scratch.staging_tex = None;
            scratch.out_ring.clear();
        }

        /// Resolves `surface` into an `ID3D11Texture2D` accessible on `self.device` with zero CPU
        /// copy (direct borrow on same device, or `OpenSharedResource` across devices on the same
        /// adapter).
        fn resolve_source_texture(
            &self,
            surface: &WinDxgiSurface,
        ) -> HwResult<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC, bool)> {
            let same_device = surface.d3d11_device().as_raw() == self.device.as_raw();
            let tex = if same_device {
                surface.d3d11_texture().clone()
            } else {
                let handle = surface.shared_handle();
                if handle == 0 {
                    return Err(HwError::Unsupported(
                        "WinDxgiSurface lacks a DXGI shared handle for cross-device zero-copy binding"
                            .to_owned(),
                    ));
                }
                if surface.adapter_luid() != 0
                    && self.adapter_luid != 0
                    && surface.adapter_luid() != self.adapter_luid
                {
                    return Err(HwError::Unsupported(format!(
                        "WinDxgiSurface adapter LUID {:#x} differs from presenter adapter {:#x}",
                        surface.adapter_luid(),
                        self.adapter_luid
                    )));
                }
                let mut opened: Option<ID3D11Texture2D> = None;
                // SAFETY: `handle` is a live `D3D11_RESOURCE_MISC_SHARED` handle owned by `surface`
                // on the same adapter LUID.
                unsafe {
                    self.device.OpenSharedResource::<ID3D11Texture2D>(
                        HANDLE(handle as *mut c_void),
                        &raw mut opened,
                    )
                }
                .map_err(|e| map_win_err("ID3D11Device::OpenSharedResource failed", &e))?;
                opened.ok_or_else(|| {
                    HwError::Surface("OpenSharedResource succeeded with null texture".to_owned())
                })?
            };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: Valid COM pointer.
            unsafe { tex.GetDesc(&raw mut desc) };
            if desc.Width != surface.width() || desc.Height != surface.height() {
                return Err(HwError::Surface(format!(
                    "resolved D3D11 texture dimensions {}x{} do not match surface {}x{}",
                    desc.Width,
                    desc.Height,
                    surface.width(),
                    surface.height(),
                )));
            }
            Ok((tex, desc, true))
        }

        /// Binds input plane SRVs `(plane0_srv, plane1_srv, effective_pixel_format)` directly over
        /// `src_tex` (zero copy), using a GPU-only copy/VideoProcessor fallback ONLY if `src_tex`
        /// lacks `D3D11_BIND_SHADER_RESOURCE`.
        fn bind_input_srvs(
            &self,
            scratch: &mut ComposerScratch,
            ctx: &ID3D11DeviceContext,
            src_tex: &ID3D11Texture2D,
            src_desc: &D3D11_TEXTURE2D_DESC,
            pixel_format: PixelFormat,
            color_space: WinColorSpace,
        ) -> HwResult<(
            ID3D11ShaderResourceView,
            ID3D11ShaderResourceView,
            PixelFormat,
        )> {
            let has_srv_flag = (src_desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32) != 0;
            match pixel_format {
                PixelFormat::Bgra8 => {
                    if has_srv_flag
                        && let Ok(srv0) = create_srv_2d(&self.device, src_tex, src_desc.Format)
                    {
                        return Ok((srv0, self.dummy_rgba_srv.clone(), PixelFormat::Bgra8));
                    }
                    // GPU-to-GPU copy into shader-readable texture with identical DXGI format (zero CPU readback).
                    let needs_alloc =
                        !scratch
                            .bgra_copy_tex
                            .as_ref()
                            .is_some_and(|(w, h, fmt, _, _)| {
                                *w == src_desc.Width
                                    && *h == src_desc.Height
                                    && *fmt == src_desc.Format
                            });
                    if needs_alloc {
                        let tex = create_default_tex2d(
                            &self.device,
                            src_desc.Width,
                            src_desc.Height,
                            src_desc.Format,
                            D3D11_BIND_SHADER_RESOURCE.0 as u32,
                            0,
                        )?;
                        let srv = create_srv_2d(&self.device, &tex, src_desc.Format)?;
                        scratch.bgra_copy_tex =
                            Some((src_desc.Width, src_desc.Height, src_desc.Format, tex, srv));
                    }
                    let (_, _, _, copy_tex, copy_srv) = scratch
                        .bgra_copy_tex
                        .as_ref()
                        .ok_or_else(|| HwError::Surface("bgra copy texture missing".to_owned()))?;
                    // SAFETY: Both textures have matching `(Width, Height, Format)` on `self.device`.
                    unsafe { ctx.CopyResource(copy_tex, src_tex) };
                    Ok((
                        copy_srv.clone(),
                        self.dummy_rgba_srv.clone(),
                        PixelFormat::Bgra8,
                    ))
                }
                PixelFormat::Nv12 | PixelFormat::P010 => {
                    let (p0_fmt, p1_fmt) = if pixel_format == PixelFormat::P010 {
                        (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM)
                    } else {
                        (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM)
                    };
                    if has_srv_flag
                        && let (Ok(srv0), Ok(srv1)) = (
                            create_srv_2d(&self.device, src_tex, p0_fmt),
                            create_srv_2d(&self.device, src_tex, p1_fmt),
                        )
                    {
                        return Ok((srv0, srv1, pixel_format));
                    }
                    // GPU-only `ID3D11VideoProcessor` fallback for NV12/P010 textures lacking SRV bind.
                    let needs_vp = !scratch.vp_fallback.as_ref().is_some_and(|vp| {
                        vp.width == src_desc.Width
                            && vp.height == src_desc.Height
                            && vp.color_space == color_space
                    });
                    if needs_vp {
                        scratch.vp_fallback = Some(VideoProcessorBlitFallback::new(
                            &self.device,
                            ctx,
                            src_desc.Width,
                            src_desc.Height,
                            color_space,
                        )?);
                    }
                    let vp = scratch
                        .vp_fallback
                        .as_ref()
                        .ok_or_else(|| HwError::Surface("VP fallback unavailable".to_owned()))?;
                    let srv0 = vp.convert_to_bgra_srv(src_tex)?;
                    Ok((srv0, self.dummy_rgba_srv.clone(), PixelFormat::Bgra8))
                }
            }
        }

        /// Executes the hybrid `R8UI` mask + AMD `FidelityFX` CAS compute shader directly into
        /// `target_uav` (`DXGI_FORMAT_R8G8B8A8_UNORM`), returning detailed timing telemetry.
        #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
        pub(super) fn dispatch_into_uav(
            &self,
            surface: &WinDxgiSurface,
            hybrid: Option<HybridOverlayInput<'_>>,
            cas_sharpness: f32,
            color_space: WinColorSpace,
            target_uav: &ID3D11UnorderedAccessView,
            dst_rgba: Option<(&ID3D11Texture2D, &mut [u8])>,
        ) -> HwResult<GpuComposeTiming> {
            let total_start = Instant::now();
            let width = surface.width();
            let height = surface.height();

            let (sharp_tiles, video_tiles, mask_meta) = if let Some(ov) = hybrid {
                let (sharp, video) = ov.validate_and_count(width, height)?;
                (
                    sharp,
                    video,
                    Some((ov.mask_cols, ov.mask_rows, ov.tile_size)),
                )
            } else {
                (0u32, 0u32, None)
            };

            if let Some((_, ref buf)) = dst_rgba {
                let expected = PixelFormat::bgra_byte_len(width, height)?;
                if buf.len() < expected {
                    return Err(HwError::InvalidInput(format!(
                        "dst_rgba buffer smaller than {expected} bytes (got {})",
                        buf.len()
                    )));
                }
            }

            // Lock order: `scratch` BEFORE `context` (never inverted).
            let mut scratch = self.scratch.lock().unwrap_or_else(PoisonError::into_inner);
            let ctx = self.context.lock().unwrap_or_else(PoisonError::into_inner);

            let bind_start = Instant::now();
            let (src_tex, src_desc, zero_copy) = self.resolve_source_texture(surface)?;
            let (plane0_srv, plane1_srv, effective_fmt) = self.bind_input_srvs(
                &mut scratch,
                &ctx,
                &src_tex,
                &src_desc,
                surface.pixel_format(),
                color_space,
            )?;
            let bind_latency_us =
                u64::try_from(bind_start.elapsed().as_micros()).unwrap_or(u64::MAX);

            let (lossless_srv, mask_srv) = if let Some(ov) = hybrid {
                let need_lossless = !scratch
                    .lossless_tex
                    .as_ref()
                    .is_some_and(|(w, h, _, _)| *w == width && *h == height);
                if need_lossless {
                    let tex = create_default_tex2d(
                        &self.device,
                        width,
                        height,
                        DXGI_FORMAT_R8G8B8A8_UNORM,
                        D3D11_BIND_SHADER_RESOURCE.0 as u32,
                        0,
                    )?;
                    let srv = create_srv_2d(&self.device, &tex, DXGI_FORMAT_R8G8B8A8_UNORM)?;
                    scratch.lossless_tex = Some((width, height, tex, srv));
                }
                let need_mask = !scratch
                    .mask_tex
                    .as_ref()
                    .is_some_and(|(c, r, _, _)| *c == ov.mask_cols && *r == ov.mask_rows);
                if need_mask {
                    let tex = create_default_tex2d(
                        &self.device,
                        ov.mask_cols,
                        ov.mask_rows,
                        DXGI_FORMAT_R8_UINT,
                        D3D11_BIND_SHADER_RESOURCE.0 as u32,
                        0,
                    )?;
                    let srv = create_srv_2d(&self.device, &tex, DXGI_FORMAT_R8_UINT)?;
                    scratch.mask_tex = Some((ov.mask_cols, ov.mask_rows, tex, srv));
                }
                let (_, _, lossless_tex, lossless_srv) = scratch
                    .lossless_tex
                    .as_ref()
                    .ok_or_else(|| HwError::Surface("lossless texture missing".to_owned()))?;
                let (_, _, mask_tex, mask_srv) = scratch
                    .mask_tex
                    .as_ref()
                    .ok_or_else(|| HwError::Surface("mask texture missing".to_owned()))?;
                // SAFETY: Both buffers were validated to contain at least `width * height * 4` and
                // `mask_cols * mask_rows` bytes respectively.
                unsafe {
                    ctx.UpdateSubresource(
                        lossless_tex,
                        0,
                        None,
                        ov.lossless_rgba.as_ptr().cast::<c_void>(),
                        width.saturating_mul(4),
                        0,
                    );
                    ctx.UpdateSubresource(
                        mask_tex,
                        0,
                        None,
                        ov.tile_mask_r8.as_ptr().cast::<c_void>(),
                        ov.mask_cols,
                        0,
                    );
                }
                (lossless_srv.clone(), mask_srv.clone())
            } else {
                (self.dummy_rgba_srv.clone(), self.dummy_r8u_srv.clone())
            };

            let uniforms = WinCasUniforms::build(
                width,
                height,
                effective_fmt,
                color_space,
                mask_meta,
                cas_sharpness,
            )?;

            let gpu_start = Instant::now();
            let srvs = [
                Some(plane0_srv),
                Some(plane1_srv),
                Some(lossless_srv),
                Some(mask_srv),
            ];
            let samplers = [
                Some(self.sampler_linear.clone()),
                Some(self.sampler_point.clone()),
            ];
            let cbuffers = [Some(self.cbuffer.clone())];
            let uav_opt = Some(target_uav.clone());
            let (gx, gy, gz) = compute_dispatch_groups(width, height);
            let null_srvs: [Option<ID3D11ShaderResourceView>; 4] = [None, None, None, None];
            let null_uav: Option<ID3D11UnorderedAccessView> = None;

            // SAFETY: All bound D3D11 views, constant buffers, samplers, and compute shader belong
            // to `self.device` and stay alive across `Dispatch`; bindings are explicitly cleared
            // immediately after dispatch so swapchain buffers have zero lingering UAV references.
            unsafe {
                ctx.UpdateSubresource(
                    &self.cbuffer,
                    0,
                    None,
                    (&raw const uniforms).cast::<c_void>(),
                    0,
                    0,
                );
                ctx.CSSetShader(&self.compute_shader, None);
                ctx.CSSetConstantBuffers(0, Some(&cbuffers));
                ctx.CSSetSamplers(0, Some(&samplers));
                ctx.CSSetShaderResources(0, Some(&srvs));
                ctx.CSSetUnorderedAccessViews(0, 1, Some(&raw const uav_opt), None);
                ctx.Dispatch(gx, gy, gz);
                ctx.CSSetUnorderedAccessViews(0, 1, Some(&raw const null_uav), None);
                ctx.CSSetShaderResources(0, Some(&null_srvs));
                ctx.CSSetShader(None, None);
            }
            let gpu_compose_us = u64::try_from(gpu_start.elapsed().as_micros()).unwrap_or(u64::MAX);

            let mut readback_us = 0u64;
            if let Some((out_tex, dst)) = dst_rgba {
                let rb_start = Instant::now();
                let need_staging = !scratch
                    .staging_tex
                    .as_ref()
                    .is_some_and(|(w, h, _)| *w == width && *h == height);
                if need_staging {
                    let st_desc = D3D11_TEXTURE2D_DESC {
                        Width: width,
                        Height: height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut st: Option<ID3D11Texture2D> = None;
                    // SAFETY: Valid RGBA8 staging descriptor.
                    unsafe {
                        self.device
                            .CreateTexture2D(&raw const st_desc, None, Some(&raw mut st))
                    }
                    .map_err(|e| map_win_err("CreateTexture2D (CAS staging) failed", &e))?;
                    let st = st.ok_or_else(|| {
                        HwError::Surface("CAS staging texture returned null".to_owned())
                    })?;
                    scratch.staging_tex = Some((width, height, st));
                }
                let (_, _, staging) = scratch
                    .staging_tex
                    .as_ref()
                    .ok_or_else(|| HwError::Surface("CAS staging missing".to_owned()))?;
                // SAFETY: `staging` and `out_tex` have matching `(width, height)` `R8G8B8A8_UNORM`.
                unsafe { ctx.CopyResource(staging, out_tex) };
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                // SAFETY: `staging` has `D3D11_USAGE_STAGING` + `D3D11_CPU_ACCESS_READ`.
                unsafe { ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped)) }
                    .map_err(|e| map_win_err("CAS staging Map failed", &e))?;
                let copy_res = (|| -> HwResult<()> {
                    if mapped.pData.is_null() {
                        return Err(HwError::Surface("CAS staging map returned null".to_owned()));
                    }
                    let row_bytes = (width as usize) * 4;
                    let pitch = mapped.RowPitch as usize;
                    if pitch < row_bytes {
                        return Err(HwError::Surface(
                            "CAS staging RowPitch smaller than row width".to_owned(),
                        ));
                    }
                    let total_mapped = (height as usize)
                        .checked_mul(pitch)
                        .ok_or_else(|| HwError::Surface("CAS staging size overflow".to_owned()))?;
                    // SAFETY: Mapped staging memory stays valid until `ctx.Unmap` below.
                    let src_bytes =
                        unsafe { slice::from_raw_parts(mapped.pData.cast::<u8>(), total_mapped) };
                    for y in 0..(height as usize) {
                        let s_off = y * pitch;
                        let d_off = y * row_bytes;
                        dst[d_off..d_off + row_bytes]
                            .copy_from_slice(&src_bytes[s_off..s_off + row_bytes]);
                    }
                    Ok(())
                })();
                // SAFETY: Always paired with `Map`.
                unsafe { ctx.Unmap(staging, 0) };
                copy_res?;
                readback_us = u64::try_from(rb_start.elapsed().as_micros()).unwrap_or(u64::MAX);
            }

            let total_us = u64::try_from(total_start.elapsed().as_micros()).unwrap_or(u64::MAX);
            Ok(GpuComposeTiming {
                bind_latency_us,
                gpu_compose_us,
                readback_us,
                total_us,
                width,
                height,
                surface_id: (surface.shared_handle() & 0xFFFF_FFFF) as u32,
                zero_copy,
                cas_applied: uniforms.cas_applied(),
                hybrid_mask_applied: hybrid.is_some(),
                sharp_tiles,
                video_tiles,
            })
        }

        pub(super) fn compose_to_internal_and_optional_readback(
            &self,
            surface: &WinDxgiSurface,
            hybrid: Option<HybridOverlayInput<'_>>,
            cas_sharpness: f32,
            color_space: WinColorSpace,
            dst_rgba: Option<&mut [u8]>,
        ) -> HwResult<GpuComposeTiming> {
            let width = surface.width();
            let height = surface.height();
            let (out_tex, out_uav) = {
                let mut scratch = self.scratch.lock().unwrap_or_else(PoisonError::into_inner);
                let need_out = !scratch
                    .out_tex
                    .as_ref()
                    .is_some_and(|(w, h, _, _)| *w == width && *h == height);
                if need_out {
                    let tex = create_default_tex2d(
                        &self.device,
                        width,
                        height,
                        DXGI_FORMAT_R8G8B8A8_UNORM,
                        (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                        0,
                    )?;
                    let uav = create_uav_2d(&self.device, &tex, DXGI_FORMAT_R8G8B8A8_UNORM)?;
                    scratch.out_tex = Some((width, height, tex, uav));
                }
                let (_, _, tex, uav) = scratch
                    .out_tex
                    .as_ref()
                    .ok_or_else(|| HwError::Surface("CAS output texture missing".to_owned()))?;
                (tex.clone(), uav.clone())
            };
            self.dispatch_into_uav(
                surface,
                hybrid,
                cas_sharpness,
                color_space,
                &out_uav,
                dst_rgba.map(|buf| (&out_tex, buf)),
            )
        }

        #[allow(clippy::too_many_lines)]
        pub(super) fn compose_to_pooled_surface(
            &self,
            surface: &WinDxgiSurface,
            hybrid: Option<HybridOverlayInput<'_>>,
            cas_sharpness: f32,
            color_space: WinColorSpace,
        ) -> HwResult<(WinDxgiSurface, GpuComposeTiming)> {
            const MAX_RING_SLOTS: usize = 4;
            let width = surface.width();
            let height = surface.height();

            // `WinDxgiSurface` with `PixelFormat::Bgra8` expects `DXGI_FORMAT_B8G8R8A8_UNORM`
            // backing so both zero-copy DComp presentation AND `read_rgba_into` preserve exact R/B
            // channel ordering. Verify typed UAV support on `B8G8R8A8_UNORM` before creating ring slots.
            // SAFETY: Read-only format capability query on `self.device`.
            let bgra_uav_ok = unsafe { self.device.CheckFormatSupport(DXGI_FORMAT_B8G8R8A8_UNORM) }
                .is_ok_and(|flags| {
                    (flags & (D3D11_FORMAT_SUPPORT_TYPED_UNORDERED_ACCESS_VIEW.0 as u32)) != 0
                });
            if !bgra_uav_ok {
                return Err(HwError::Unsupported(
                    "GPU adapter does not support typed UAV stores on DXGI_FORMAT_B8G8R8A8_UNORM"
                        .to_owned(),
                ));
            }

            let (slot_tex, slot_uav, shared_handle, token) = {
                let mut scratch = self.scratch.lock().unwrap_or_else(PoisonError::into_inner);
                if scratch
                    .out_ring
                    .first()
                    .is_some_and(|s| s.width != width || s.height != height)
                {
                    scratch.out_ring.clear();
                }
                if let Some(slot) = scratch
                    .out_ring
                    .iter()
                    .find(|s| Arc::strong_count(&s.token) == 1)
                {
                    (
                        slot.texture.clone(),
                        slot.uav.clone(),
                        slot.shared_handle,
                        Some(Arc::clone(&slot.token)),
                    )
                } else {
                    let bind =
                        (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
                    let (tex, shared_ok) = match create_default_tex2d(
                        &self.device,
                        width,
                        height,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        bind,
                        D3D11_RESOURCE_MISC_SHARED.0 as u32,
                    ) {
                        Ok(t) => (t, true),
                        Err(_) => (
                            create_default_tex2d(
                                &self.device,
                                width,
                                height,
                                DXGI_FORMAT_B8G8R8A8_UNORM,
                                bind,
                                0,
                            )?,
                            false,
                        ),
                    };
                    let uav = create_uav_2d(&self.device, &tex, DXGI_FORMAT_B8G8R8A8_UNORM)?;
                    let shared_handle = if shared_ok {
                        tex.cast::<IDXGIResource>()
                            .ok()
                            // SAFETY: Texture created with `D3D11_RESOURCE_MISC_SHARED`.
                            .and_then(|r| unsafe { r.GetSharedHandle() }.ok())
                            .map_or(0, |h| h.0 as usize)
                    } else {
                        0
                    };
                    if scratch.out_ring.len() < MAX_RING_SLOTS {
                        let token = Arc::new(());
                        scratch.out_ring.push(RingOutputSlot {
                            uav: uav.clone(),
                            texture: tex.clone(),
                            shared_handle,
                            width,
                            height,
                            token: Arc::clone(&token),
                        });
                        (tex, uav, shared_handle, Some(token))
                    } else {
                        (tex, uav, shared_handle, None)
                    }
                }
            };

            let timing = self.dispatch_into_uav(
                surface,
                hybrid,
                cas_sharpness,
                color_space,
                &slot_uav,
                None,
            )?;

            if shared_handle != 0 {
                let ctx = self.context.lock().unwrap_or_else(PoisonError::into_inner);
                // SAFETY: Flush so cross-device shared texture consumers observe completed writes.
                unsafe { ctx.Flush() };
            }

            let composed = WinDxgiSurface::from_d3d11_texture(
                slot_tex,
                Arc::clone(&self.context),
                self.device.clone(),
                width,
                height,
                PixelFormat::Bgra8,
                self.adapter_luid,
                shared_handle,
                token,
            );
            Ok((composed, timing))
        }
    }

    /// `DirectComposition` + DXGI Flip-Sequential swapchain state bound to a single `ID3D11Device`.
    ///
    /// Fields are declared in strict COM child-before-parent drop order so tearing down a device
    /// or dropping the host releases visuals, clip, transforms, swapchains, and composition target
    /// before `dcomp_device` and `composer` (`ID3D11Device`).
    struct DCompSession {
        backdrop_scale: IDCompositionScaleTransform,
        video_scale: IDCompositionScaleTransform,
        stage_clip: IDCompositionRectangleClip,
        video_visual: IDCompositionVisual,
        backdrop_visual: IDCompositionVisual,
        root_visual: IDCompositionVisual,
        video_swapchain: Option<(IDXGISwapChain1, bool)>,
        backdrop_swapchain: IDXGISwapChain1,
        target: Option<IDCompositionTarget>,
        dxgi_factory: IDXGIFactory2,
        dcomp_device: IDCompositionDevice,
        composer: ComposerInner,
    }

    impl Drop for DCompSession {
        fn drop(&mut self) {
            // Detach visual root and commit best-effort before releasing COM objects.
            if let Some(ref target) = self.target {
                // SAFETY: Best-effort cleanup of DirectComposition root on drop; never panics.
                unsafe {
                    let _ = target.SetRoot(None);
                    let _ = self.dcomp_device.Commit();
                }
            }
        }
    }

    fn create_composition_swapchain(
        factory: &IDXGIFactory2,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        want_uav: bool,
    ) -> HwResult<(IDXGISwapChain1, bool)> {
        let make_desc = |usage, alpha_mode| DXGI_SWAP_CHAIN_DESC1 {
            Width: width.max(1),
            Height: height.max(1),
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: usage,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: alpha_mode,
            Flags: 0,
        };

        let uav_usage = DXGI_USAGE_RENDER_TARGET_OUTPUT | DXGI_USAGE_UNORDERED_ACCESS;
        if want_uav {
            for alpha in [DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED] {
                let desc = make_desc(uav_usage, alpha);
                // SAFETY: Valid `ID3D11Device` and `DXGI_SWAP_CHAIN_DESC1` for DirectComposition.
                if let Ok(sc) =
                    unsafe { factory.CreateSwapChainForComposition(device, &raw const desc, None) }
                {
                    return Ok((sc, true));
                }
            }
        }
        // Fallback: render-target-only swapchain (composer writes internal UAV + GPU `CopyResource`).
        let mut last_err = None;
        for alpha in [DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED] {
            let desc = make_desc(DXGI_USAGE_RENDER_TARGET_OUTPUT, alpha);
            // SAFETY: Valid fallback descriptor.
            match unsafe { factory.CreateSwapChainForComposition(device, &raw const desc, None) } {
                Ok(sc) => return Ok((sc, false)),
                Err(e) => last_err = Some(e),
            }
        }
        Err(map_win_err(
            "IDXGIFactory2::CreateSwapChainForComposition failed",
            &last_err
                .unwrap_or_else(|| windows_core::Error::from(windows::Win32::Foundation::E_FAIL)),
        ))
    }

    impl DCompSession {
        fn new(preferred_luid: Option<u64>) -> HwResult<Self> {
            let bundle = create_d3d11_device_bundle(preferred_luid)?;
            let dxgi_device: IDXGIDevice = bundle
                .device
                .cast()
                .map_err(|e| map_win_err("DComp ID3D11Device -> IDXGIDevice", &e))?;
            // SAFETY: Valid `IDXGIDevice`.
            let adapter = unsafe { dxgi_device.GetAdapter() }
                .map_err(|e| map_win_err("DComp IDXGIDevice::GetAdapter", &e))?;
            // SAFETY: Query parent `IDXGIFactory2` for `CreateSwapChainForComposition`.
            let dxgi_factory: IDXGIFactory2 = unsafe { adapter.GetParent() }
                .map_err(|e| map_win_err("DComp IDXGIAdapter::GetParent(IDXGIFactory2)", &e))?;

            // SAFETY: Standard DirectComposition device bound to our D3D11 `IDXGIDevice`.
            let dcomp_device: IDCompositionDevice =
                unsafe { DCompositionCreateDevice(&dxgi_device) }
                    .map_err(|e| map_win_err("DCompositionCreateDevice failed", &e))?;

            // SAFETY: Creates DirectComposition visual hierarchy & reusable transforms/clip.
            let root_visual = unsafe { dcomp_device.CreateVisual() }
                .map_err(|e| map_win_err("IDCompositionDevice::CreateVisual (root)", &e))?;
            let backdrop_visual = unsafe { dcomp_device.CreateVisual() }
                .map_err(|e| map_win_err("IDCompositionDevice::CreateVisual (backdrop)", &e))?;
            let video_visual = unsafe { dcomp_device.CreateVisual() }
                .map_err(|e| map_win_err("IDCompositionDevice::CreateVisual (video)", &e))?;
            let stage_clip = unsafe { dcomp_device.CreateRectangleClip() }
                .map_err(|e| map_win_err("IDCompositionDevice::CreateRectangleClip", &e))?;
            let backdrop_scale = unsafe { dcomp_device.CreateScaleTransform() }.map_err(|e| {
                map_win_err("IDCompositionDevice::CreateScaleTransform (backdrop)", &e)
            })?;
            let video_scale = unsafe { dcomp_device.CreateScaleTransform() }.map_err(|e| {
                map_win_err("IDCompositionDevice::CreateScaleTransform (video)", &e)
            })?;

            let (backdrop_swapchain, _) = create_composition_swapchain(
                &dxgi_factory,
                &bundle.device,
                BACKDROP_SWAPCHAIN_DIM,
                BACKDROP_SWAPCHAIN_DIM,
                false,
            )?;

            // SAFETY: Wire visual interpolation, clipping, transforms, and backdrop content.
            unsafe {
                backdrop_visual
                    .SetContent(&backdrop_swapchain)
                    .map_err(|e| map_win_err("backdrop_visual.SetContent", &e))?;
                backdrop_visual
                    .SetTransform(&backdrop_scale)
                    .map_err(|e| map_win_err("backdrop_visual.SetTransform", &e))?;
                video_visual
                    .SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR)
                    .map_err(|e| map_win_err("video_visual.SetBitmapInterpolationMode", &e))?;
                video_visual
                    .SetBorderMode(DCOMPOSITION_BORDER_MODE_HARD)
                    .map_err(|e| map_win_err("video_visual.SetBorderMode", &e))?;
                video_visual
                    .SetTransform(&video_scale)
                    .map_err(|e| map_win_err("video_visual.SetTransform", &e))?;
                root_visual
                    .SetClip(&stage_clip)
                    .map_err(|e| map_win_err("root_visual.SetClip", &e))?;
                root_visual
                    .AddVisual(&backdrop_visual, false, None)
                    .map_err(|e| map_win_err("root_visual.AddVisual(backdrop)", &e))?;
                root_visual
                    .AddVisual(&video_visual, true, &backdrop_visual)
                    .map_err(|e| map_win_err("root_visual.AddVisual(video)", &e))?;
            }

            let composer = ComposerInner::from_bundle(bundle)?;

            Ok(Self {
                backdrop_scale,
                video_scale,
                stage_clip,
                video_visual,
                backdrop_visual,
                root_visual,
                video_swapchain: None,
                backdrop_swapchain,
                target: None,
                dxgi_factory,
                dcomp_device,
                composer,
            })
        }

        fn check_device_healthy(&self) -> bool {
            // SAFETY: Read-only DComp device state query (detects DWM restart / GPU TDR).
            let dcomp_ok = unsafe { self.dcomp_device.CheckDeviceState() }
                .is_ok_and(windows_core::BOOL::as_bool);
            if !dcomp_ok {
                return false;
            }
            // SAFETY: Read-only D3D11 device-removed reason query (`S_OK` when healthy).
            unsafe { self.composer.device().GetDeviceRemovedReason() }.is_ok()
        }

        fn attach_hwnd(&mut self, hwnd_raw: isize) -> HwResult<()> {
            if let Some(prev) = self.target.take() {
                // SAFETY: Detaches previous target cleanly before rebinding.
                unsafe {
                    let _ = prev.SetRoot(None);
                    let _ = self.dcomp_device.Commit();
                }
            }
            let hwnd = HWND(hwnd_raw as *mut c_void);
            // SAFETY: Non-topmost target attaches DirectComposition visual tree to `hwnd` without
            // intercepting Win32 input or covering child HWNDs.
            let target = unsafe { self.dcomp_device.CreateTargetForHwnd(hwnd, false) }
                .map_err(|e| map_win_err("IDCompositionDevice::CreateTargetForHwnd", &e))?;
            self.target = Some(target);
            Ok(())
        }

        fn clear_backdrop(&self, rgba: [f32; 4]) -> HwResult<()> {
            // SAFETY: Buffer 0 is the current writable backbuffer of `backdrop_swapchain`.
            let backbuf: ID3D11Texture2D = unsafe { self.backdrop_swapchain.GetBuffer(0) }
                .map_err(|e| map_win_err("backdrop_swapchain.GetBuffer(0)", &e))?;
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            // SAFETY: Valid backbuffer on `self.composer.device()`.
            unsafe {
                self.composer
                    .device()
                    .CreateRenderTargetView(&backbuf, None, Some(&raw mut rtv))
            }
            .map_err(|e| map_win_err("backdrop CreateRenderTargetView", &e))?;
            let rtv = rtv.ok_or_else(|| HwError::Surface("backdrop RTV null".to_owned()))?;
            {
                let ctx = self
                    .composer
                    .context()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                // SAFETY: Immediate context serialized via mutex; clear and immediately unbind RTV.
                unsafe {
                    ctx.ClearRenderTargetView(&rtv, &rgba);
                    ctx.OMSetRenderTargets(None, None);
                }
            }
            drop(rtv);
            drop(backbuf);
            // SAFETY: Present opaque solid backdrop immediately; DComp `Commit` synchronizes scanout.
            let hr = unsafe { self.backdrop_swapchain.Present(0, DXGI_PRESENT(0)) };
            hr.ok()
                .map_err(|e| map_win_err("backdrop_swapchain.Present", &e))
        }

        fn ensure_video_swapchain(&mut self, width: u32, height: u32) -> HwResult<()> {
            if let Some((ref sc, _)) = self.video_swapchain {
                {
                    let ctx = self
                        .composer
                        .context()
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    // SAFETY: Flush & clear bindings before `ResizeBuffers` so no backbuffer refs remain.
                    unsafe {
                        ctx.OMSetRenderTargets(None, None);
                        ctx.Flush();
                    }
                }
                // SAFETY: All references to backbuffers were dropped above.
                let resize_res = unsafe {
                    sc.ResizeBuffers(
                        2,
                        width,
                        height,
                        DXGI_FORMAT_R8G8B8A8_UNORM,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )
                };
                if let Err(err) = resize_res {
                    if is_device_lost_hresult(err.code().0) {
                        return Err(map_win_err("video_swapchain.ResizeBuffers", &err));
                    }
                    // If `ResizeBuffers` fails for a non-device-lost driver quirk, recreate swapchain cleanly.
                    // SAFETY: Detach old swapchain from visual before dropping.
                    unsafe {
                        let _ = self.video_visual.SetContent(None);
                    }
                    self.video_swapchain = None;
                } else {
                    return Ok(());
                }
            }

            let (sc, has_uav) = create_composition_swapchain(
                &self.dxgi_factory,
                self.composer.device(),
                width,
                height,
                true,
            )?;
            // SAFETY: Bind new composition swapchain to `video_visual`.
            unsafe { self.video_visual.SetContent(&sc) }
                .map_err(|e| map_win_err("video_visual.SetContent", &e))?;
            self.video_swapchain = Some((sc, has_uav));
            Ok(())
        }

        fn apply_layout(&self, layout: &WinPresentLayout) -> HwResult<()> {
            let (cl, ct, cr, cb) = layout.stage_clip;
            // SAFETY: All DirectComposition objects belong to `self.dcomp_device`.
            unsafe {
                self.stage_clip
                    .SetLeft2(cl)
                    .map_err(|e| map_win_err("stage_clip.SetLeft2", &e))?;
                self.stage_clip
                    .SetTop2(ct)
                    .map_err(|e| map_win_err("stage_clip.SetTop2", &e))?;
                self.stage_clip
                    .SetRight2(cr)
                    .map_err(|e| map_win_err("stage_clip.SetRight2", &e))?;
                self.stage_clip
                    .SetBottom2(cb)
                    .map_err(|e| map_win_err("stage_clip.SetBottom2", &e))?;

                self.backdrop_visual
                    .SetOffsetX2(layout.backdrop_offset.0)
                    .map_err(|e| map_win_err("backdrop_visual.SetOffsetX2", &e))?;
                self.backdrop_visual
                    .SetOffsetY2(layout.backdrop_offset.1)
                    .map_err(|e| map_win_err("backdrop_visual.SetOffsetY2", &e))?;
                self.backdrop_scale
                    .SetScaleX2(layout.backdrop_scale.0)
                    .map_err(|e| map_win_err("backdrop_scale.SetScaleX2", &e))?;
                self.backdrop_scale
                    .SetScaleY2(layout.backdrop_scale.1)
                    .map_err(|e| map_win_err("backdrop_scale.SetScaleY2", &e))?;

                self.video_visual
                    .SetOffsetX2(layout.video_offset.0)
                    .map_err(|e| map_win_err("video_visual.SetOffsetX2", &e))?;
                self.video_visual
                    .SetOffsetY2(layout.video_offset.1)
                    .map_err(|e| map_win_err("video_visual.SetOffsetY2", &e))?;
                self.video_scale
                    .SetScaleX2(layout.video_scale.0)
                    .map_err(|e| map_win_err("video_scale.SetScaleX2", &e))?;
                self.video_scale
                    .SetScaleY2(layout.video_scale.1)
                    .map_err(|e| map_win_err("video_scale.SetScaleY2", &e))?;
            }
            Ok(())
        }

        fn present_surface_into_swapchain(
            &mut self,
            surface: &WinDxgiSurface,
            hybrid: Option<HybridOverlayInput<'_>>,
            cas_sharpness: f32,
            color_space: WinColorSpace,
        ) -> HwResult<GpuComposeTiming> {
            let (sc, has_uav) = {
                let (sc, has_uav) = self.video_swapchain.as_ref().ok_or_else(|| {
                    HwError::Surface("video swapchain not initialized".to_owned())
                })?;
                (sc.clone(), *has_uav)
            };

            // SAFETY: Buffer 0 is the current writable backbuffer of `video_swapchain`.
            let backbuf: ID3D11Texture2D = unsafe { sc.GetBuffer(0) }
                .map_err(|e| map_win_err("video_swapchain.GetBuffer(0)", &e))?;

            let mut direct_uav = None;
            if has_uav {
                match create_uav_2d(self.composer.device(), &backbuf, DXGI_FORMAT_R8G8B8A8_UNORM) {
                    Ok(uav) => direct_uav = Some(uav),
                    Err(err) if is_hw_err_device_lost(&err) => return Err(err),
                    Err(_) => {
                        // Some WDDM drivers accept `DXGI_USAGE_UNORDERED_ACCESS` on swapchain
                        // creation yet reject backbuffer UAV binding; downgrade permanently to
                        // internal-UAV + VRAM `CopyResource` instead of failing the frame.
                        if let Some((_, ref mut flag)) = self.video_swapchain {
                            *flag = false;
                        }
                    }
                }
            }

            let timing = if let Some(uav) = direct_uav {
                let res = self.composer.dispatch_into_uav(
                    surface,
                    hybrid,
                    cas_sharpness,
                    color_space,
                    &uav,
                    None,
                );
                drop(uav);
                res?
            } else {
                // Swapchain lacked backbuffer UAV support: run CS into internal UAV texture
                // and perform a pure VRAM-to-VRAM `CopyResource` into the backbuffer.
                let t = self.composer.compose_to_internal_and_optional_readback(
                    surface,
                    hybrid,
                    cas_sharpness,
                    color_space,
                    None,
                )?;
                let scratch = self
                    .composer
                    .scratch
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let ctx = self
                    .composer
                    .context()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some((_, _, ref composed_tex, _)) = scratch.out_tex {
                    // SAFETY: Both textures are `(width, height)` `DXGI_FORMAT_R8G8B8A8_UNORM`.
                    unsafe { ctx.CopyResource(&backbuf, composed_tex) };
                }
                t
            };
            drop(backbuf);

            // SAFETY: Non-blocking flip-sequential present; DirectComposition `Commit` handles VSync.
            let hr = unsafe { sc.Present(0, DXGI_PRESENT(0)) };
            hr.ok()
                .map_err(|e| map_win_err("video_swapchain.Present", &e))?;
            Ok(timing)
        }

        fn set_visible_and_commit(&self, visible: bool) -> HwResult<()> {
            if let Some(ref target) = self.target {
                // SAFETY: Valid `IDCompositionTarget` and `IDCompositionVisual`.
                unsafe {
                    if visible {
                        target
                            .SetRoot(&self.root_visual)
                            .map_err(|e| map_win_err("IDCompositionTarget::SetRoot(root)", &e))?;
                    } else {
                        target
                            .SetRoot(None)
                            .map_err(|e| map_win_err("IDCompositionTarget::SetRoot(None)", &e))?;
                    }
                    self.dcomp_device
                        .Commit()
                        .map_err(|e| map_win_err("IDCompositionDevice::Commit", &e))?;
                }
            }
            Ok(())
        }

        fn detach_target(&mut self) {
            if let Some(target) = self.target.take() {
                // SAFETY: Best-effort detach & commit.
                unsafe {
                    let _ = target.SetRoot(None);
                    let _ = self.dcomp_device.Commit();
                }
            }
        }
    }

    #[derive(Debug, Clone, Copy)]
    pub(super) struct SyncDirtyFlags {
        pub(super) target_rebind: bool,
        pub(super) swapchain_resize: bool,
        pub(super) backdrop_clear: bool,
        pub(super) layout_update: bool,
        pub(super) present_surface: bool,
    }

    pub(super) struct WinVideoLayerHostFfi {
        session: Option<DCompSession>,
        adapter_name: String,
    }

    impl WinVideoLayerHostFfi {
        pub(super) fn create() -> HwResult<Self> {
            let session = DCompSession::new(None)?;
            let adapter_name = session.composer.device_name().to_owned();
            Ok(Self {
                session: Some(session),
                adapter_name,
            })
        }

        pub(super) fn adapter_name(&self) -> &str {
            &self.adapter_name
        }

        pub(super) fn adapter_luid(&self) -> u64 {
            self.session
                .as_ref()
                .map_or(0, |s| s.composer.adapter_luid())
        }

        pub(super) fn rebuild_for_luid(&mut self, preferred_luid: Option<u64>) -> HwResult<()> {
            self.session = None;
            let session = DCompSession::new(preferred_luid)?;
            session
                .composer
                .device_name()
                .clone_into(&mut self.adapter_name);
            self.session = Some(session);
            Ok(())
        }

        pub(super) fn is_device_healthy(&self) -> bool {
            self.session
                .as_ref()
                .is_some_and(DCompSession::check_device_healthy)
        }

        #[allow(clippy::too_many_arguments)]
        pub(super) fn sync_and_present(
            &mut self,
            hwnd_raw: isize,
            dirty: SyncDirtyFlags,
            layout: &WinPresentLayout,
            surface: &WinDxgiSurface,
            hybrid: Option<HybridOverlayInput<'_>>,
            cas_sharpness: f32,
            color_space: WinColorSpace,
        ) -> HwResult<(GpuComposeTiming, bool)> {
            let session = self.session.as_mut().ok_or_else(|| {
                HwError::Surface("DirectComposition session is not initialized".to_owned())
            })?;
            let did_target = dirty.target_rebind || session.target.is_none();
            if did_target {
                session.attach_hwnd(hwnd_raw)?;
            }
            let did_swapchain = dirty.swapchain_resize || session.video_swapchain.is_none();
            if did_swapchain {
                session.ensure_video_swapchain(layout.swapchain_size.0, layout.swapchain_size.1)?;
            }
            if dirty.backdrop_clear {
                session.clear_backdrop(layout.backdrop_rgba)?;
            }
            let did_present = dirty.present_surface || did_target || did_swapchain;
            let timing = if did_present {
                session.present_surface_into_swapchain(
                    surface,
                    hybrid,
                    cas_sharpness,
                    color_space,
                )?
            } else {
                GpuComposeTiming {
                    bind_latency_us: 0,
                    gpu_compose_us: 0,
                    readback_us: 0,
                    total_us: 0,
                    width: surface.width(),
                    height: surface.height(),
                    surface_id: (surface.shared_handle() & 0xFFFF_FFFF) as u32,
                    zero_copy: true,
                    cas_applied: cas_sharpness > CAS_ACTIVE_EPSILON,
                    hybrid_mask_applied: false,
                    sharp_tiles: 0,
                    video_tiles: 0,
                }
            };
            let did_layout = dirty.layout_update || did_target;
            if did_layout {
                session.apply_layout(layout)?;
            }
            if did_target || did_swapchain || dirty.backdrop_clear || did_present || did_layout {
                session.set_visible_and_commit(true)?;
            }
            Ok((timing, did_present))
        }

        pub(super) fn hide(&mut self) {
            if let Some(ref session) = self.session {
                let _ = session.set_visible_and_commit(false);
            }
        }

        pub(super) fn detach(&mut self) {
            if let Some(ref mut session) = self.session {
                session.detach_target();
            }
        }
    }

    pub(super) fn is_hw_err_device_lost(err: &HwError) -> bool {
        matches!(err, HwError::Backend { code, .. } if is_device_lost_hresult(*code))
    }

    /// Probes once whether D3D11 + `DirectComposition` + HLSL compute shader initialization works.
    pub(super) fn probe_direct_composition_available() -> bool {
        static AVAILABLE: OnceLock<bool> = OnceLock::new();
        *AVAILABLE.get_or_init(|| DCompSession::new(None).is_ok())
    }
}

// ============================================================================
// Safe Public Windows Types (`WinD3D11HybridCasComposer` & `WinVideoLayerHost`)
// ============================================================================

#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(target_os = "windows")]
use raw_window_handle::{RawWindowHandle, WindowHandle};

#[cfg(target_os = "windows")]
use crate::types::{FrameSurface, GpuComposeTiming};

#[cfg(target_os = "windows")]
use crate::win::WinDxgiSurface;

/// Probes whether Windows D3D11 + `DirectComposition` zero-copy presentation is available at runtime.
pub fn is_windows_gpu_present_available() -> bool {
    #[cfg(target_os = "windows")]
    {
        ffi::probe_direct_composition_available()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Zero-copy Windows D3D11 Compute Shader composer performing single-pass `R8UI` lossless tile
/// mask compositing + AMD `FidelityFX` Contrast-Adaptive Sharpening (CAS) directly on GPU textures,
/// mirroring macOS `MacMetalSurfacePresenter` with exact mathematical parity.
#[cfg(target_os = "windows")]
pub struct WinD3D11HybridCasComposer {
    inner: ffi::ComposerInner,
    color_space: WinColorSpace,
    presented_frames: AtomicU64,
}

#[cfg(target_os = "windows")]
impl fmt::Debug for WinD3D11HybridCasComposer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinD3D11HybridCasComposer")
            .field("device_name", &self.inner.device_name())
            .field("color_space", &self.color_space)
            .field("presented_frames", &self.presented_frames())
            .finish_non_exhaustive()
    }
}

#[cfg(target_os = "windows")]
impl WinD3D11HybridCasComposer {
    /// Initializes a standalone D3D11 compute shader composer on the default hardware GPU adapter.
    pub fn new() -> HwResult<Self> {
        let bundle = ffi::create_d3d11_device_bundle(None)?;
        let inner = ffi::ComposerInner::from_bundle(bundle)?;
        Ok(Self {
            inner,
            color_space: WinColorSpace::Bt709Studio,
            presented_frames: AtomicU64::new(0),
        })
    }

    /// Name of the active Direct3D 11 GPU adapter.
    pub fn device_name(&self) -> &str {
        self.inner.device_name()
    }

    /// Configures the YUV->RGB color matrix/range profile used for NV12 / P010 surfaces.
    pub const fn set_color_space(&mut self, color_space: WinColorSpace) {
        self.color_space = color_space;
    }

    /// Executes single-pass D3D11 GPU compositing directly over `video_surface`'s D3D11 texture:
    /// - When `lossless_rgba` and `tile_mask_r8` are supplied, preserves `mask == 0` pixels
    ///   bit-exact from `lossless_rgba` with zero error.
    /// - Runs BT.709/BT.2020 YUV->RGB + AMD `FidelityFX` CAS (`cas_sharpness` in `0.0..=1.0`) on
    ///   video pixels (`mask != 0` or pure video mode).
    /// - Optionally reads the composed RGBA8 output back into `dst_rgba` when supplied.
    pub fn compose_hybrid_cas(
        &self,
        video_surface: &dyn FrameSurface,
        lossless_rgba: Option<&[u8]>,
        tile_mask_r8: Option<(&[u8], u32, u32, u32)>,
        cas_sharpness: f32,
        dst_rgba: Option<&mut [u8]>,
    ) -> HwResult<GpuComposeTiming> {
        let Some(win_surface) = video_surface.as_any().downcast_ref::<WinDxgiSurface>() else {
            return Err(HwError::Unsupported(
                "WinD3D11HybridCasComposer::compose_hybrid_cas requires a D3D11 WinDxgiSurface"
                    .to_owned(),
            ));
        };
        let hybrid = match (lossless_rgba, tile_mask_r8) {
            (Some(rgba), Some((mask, cols, rows, tile_size))) => Some(HybridOverlayInput {
                lossless_rgba: rgba,
                tile_mask_r8: mask,
                mask_cols: cols,
                mask_rows: rows,
                tile_size,
            }),
            (None, None) => None,
            _ => {
                return Err(HwError::InvalidInput(
                    "lossless_rgba and tile_mask_r8 must either both be Some or both be None"
                        .to_owned(),
                ));
            }
        };
        let timing = self.inner.compose_to_internal_and_optional_readback(
            win_surface,
            hybrid,
            cas_sharpness,
            self.color_space,
            dst_rgba,
        )?;
        self.presented_frames.fetch_add(1, Ordering::Relaxed);
        Ok(timing)
    }

    /// Zero-copy D3D11 GPU compositing writing directly into a pooled GPU `WinDxgiSurface`
    /// (`DXGI_FORMAT_B8G8R8A8_UNORM`) with zero CPU pixel readback.
    pub fn compose_hybrid_cas_to_surface(
        &self,
        video_surface: &dyn FrameSurface,
        lossless_rgba: Option<&[u8]>,
        tile_mask_r8: Option<(&[u8], u32, u32, u32)>,
        cas_sharpness: f32,
    ) -> HwResult<(WinDxgiSurface, GpuComposeTiming)> {
        let Some(win_surface) = video_surface.as_any().downcast_ref::<WinDxgiSurface>() else {
            return Err(HwError::Unsupported(
                "WinD3D11HybridCasComposer::compose_hybrid_cas_to_surface requires a D3D11 WinDxgiSurface"
                    .to_owned(),
            ));
        };
        let hybrid = match (lossless_rgba, tile_mask_r8) {
            (Some(rgba), Some((mask, cols, rows, tile_size))) => Some(HybridOverlayInput {
                lossless_rgba: rgba,
                tile_mask_r8: mask,
                mask_cols: cols,
                mask_rows: rows,
                tile_size,
            }),
            (None, None) => None,
            _ => {
                return Err(HwError::InvalidInput(
                    "lossless_rgba and tile_mask_r8 must either both be Some or both be None"
                        .to_owned(),
                ));
            }
        };
        let (surface, timing) = self.inner.compose_to_pooled_surface(
            win_surface,
            hybrid,
            cas_sharpness,
            self.color_space,
        )?;
        self.presented_frames.fetch_add(1, Ordering::Relaxed);
        Ok((surface, timing))
    }

    /// Releases cached scratch & pooled output GPU textures.
    pub fn flush(&self) {
        self.inner.flush();
    }

    /// Total frames composed through this composer since creation.
    pub fn presented_frames(&self) -> u64 {
        self.presented_frames.load(Ordering::Relaxed)
    }
}

/// Native Windows `DirectComposition` + `D3D11` zero-copy video presenter attaching a hardware
/// `IDXGISwapChain1` (`DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL`, `DXGI_SCALING_STRETCH`) visual tree
/// directly onto a Win32 `HWND` with zero CPU readback.
///
/// Supports optional single-pass GPU `R8UI` hybrid lossless tile mask + AMD `FidelityFX` CAS
/// sharpening, DPI scaling, dynamic resize, device-lost (`DXGI_ERROR_DEVICE_REMOVED` / `RESET`)
/// recovery, hide, and detach.
#[cfg(target_os = "windows")]
pub struct WinVideoLayerHost {
    ffi: ffi::WinVideoLayerHostFfi,
    state: WinHostLifecycleState,
    color_space: WinColorSpace,
}

#[cfg(target_os = "windows")]
impl fmt::Debug for WinVideoLayerHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinVideoLayerHost")
            .field("adapter_name", &self.ffi.adapter_name())
            .field("state", &self.state)
            .field("color_space", &self.color_space)
            .finish()
    }
}

#[cfg(target_os = "windows")]
impl WinVideoLayerHost {
    /// Creates a detached `DirectComposition` + `D3D11` video layer host.
    pub fn new() -> HwResult<Self> {
        let ffi_host = ffi::WinVideoLayerHostFfi::create()?;
        let state = WinHostLifecycleState {
            adapter_luid: ffi_host.adapter_luid(),
            ..WinHostLifecycleState::default()
        };
        Ok(Self {
            ffi: ffi_host,
            state,
            color_space: WinColorSpace::Bt709Studio,
        })
    }

    /// Name of the active Direct3D 11 GPU adapter backing `DirectComposition`.
    pub fn adapter_name(&self) -> &str {
        self.ffi.adapter_name()
    }

    /// Enables or disables GPU hybrid mask + CAS sharpening during presentation.
    pub const fn set_hybrid_cas_enabled(&mut self, enabled: bool) {
        self.state.hybrid_cas_enabled = enabled;
    }

    /// Returns whether GPU hybrid mask + CAS sharpening is enabled.
    pub const fn hybrid_cas_enabled(&self) -> bool {
        self.state.hybrid_cas_enabled
    }

    /// Configures default `FidelityFX` CAS sharpness (`0.0..=1.0`, `0.0` disables sharpening).
    pub fn set_cas_sharpness(&mut self, sharpness: f32) {
        self.state.cas_sharpness = sanitize_cas_sharpness(sharpness);
    }

    /// Returns configured default `FidelityFX` CAS sharpness (`0.0..=1.0`).
    pub const fn cas_sharpness(&self) -> f32 {
        self.state.cas_sharpness
    }

    /// Configures the YUV->RGB color profile used for NV12 / P010 input surfaces.
    pub const fn set_color_space(&mut self, color_space: WinColorSpace) {
        self.color_space = color_space;
        self.state.last_presented_key = None;
    }

    /// Returns `true` when attached to a live Win32 `HWND`.
    pub const fn is_attached(&self) -> bool {
        self.state.attached_hwnd.is_some()
    }

    /// Returns `true` when the `DirectComposition` visual tree is currently visible.
    pub const fn is_visible(&self) -> bool {
        matches!(self.state.phase, WinHostPhase::AttachedVisible)
    }

    /// Total frames presented through `DirectComposition` since creation.
    pub const fn presented_frames(&self) -> u64 {
        self.state.presented_frames
    }

    /// Attaches (if needed) to the Win32 `HWND` from `window_handle`, positions the opaque stage
    /// backdrop (`stage_rect`) and zero-copy D3D11 video swapchain (`video_rect`) in logical UI
    /// coordinates scaled by `backing_scale`, and presents `surface` with zero CPU readback.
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
        let sharpness = self.state.effective_cas_sharpness(None);
        self.sync_surface_with_hybrid_cas(
            window_handle,
            stage_rect,
            video_rect,
            backing_scale,
            surface,
            backdrop_rgb,
            None,
            sharpness,
        )
        .map(|_| ())
    }

    /// Zero-copy presentation with optional single-pass `R8UI` lossless tile mask + AMD `FidelityFX`
    /// CAS sharpening directly into the `DirectComposition` `IDXGISwapChain1` backbuffer.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_surface_with_hybrid_cas(
        &mut self,
        window_handle: WindowHandle<'_>,
        stage_rect: (f64, f64, f64, f64),
        video_rect: (f64, f64, f64, f64),
        backing_scale: f64,
        surface: &dyn FrameSurface,
        backdrop_rgb: u32,
        hybrid_overlay: Option<HybridOverlayInput<'_>>,
        cas_sharpness: f32,
    ) -> HwResult<GpuComposeTiming> {
        let RawWindowHandle::Win32(win32) = window_handle.as_raw() else {
            return Err(HwError::Unsupported(
                "WinVideoLayerHost::sync_surface requires a Win32 WindowHandle".to_owned(),
            ));
        };
        let Some(win_surface) = surface.as_any().downcast_ref::<WinDxgiSurface>() else {
            return Err(HwError::Unsupported(
                "WinVideoLayerHost::sync_surface requires a D3D11 WinDxgiSurface".to_owned(),
            ));
        };

        let hwnd_raw = win32.hwnd.get();
        let layout = compute_dcomp_layout(
            stage_rect,
            video_rect,
            backing_scale,
            win_surface.width(),
            win_surface.height(),
            backdrop_rgb,
        )?;
        let effective_overlay = if self.state.hybrid_cas_enabled {
            hybrid_overlay
        } else {
            None
        };
        let effective_sharpness = self.state.effective_cas_sharpness(Some(cas_sharpness));

        self.ensure_healthy_session_for_surface(win_surface.adapter_luid())?;

        let surface_key = effective_overlay
            .is_none()
            .then_some((win_surface.surface_seq(), effective_sharpness.to_bits()));

        let res = self.try_present_once(
            hwnd_raw,
            &layout,
            backdrop_rgb,
            win_surface,
            effective_overlay,
            effective_sharpness,
        );

        match res {
            Ok((timing, did_present)) => {
                self.state.record_presented(
                    hwnd_raw,
                    self.ffi.adapter_luid(),
                    layout,
                    backdrop_rgb,
                    surface_key,
                    did_present,
                );
                Ok(timing)
            }
            Err(err) if ffi::is_hw_err_device_lost(&err) => match self.state.on_device_lost() {
                DeviceRecoveryAction::RebuildDevice => {
                    let luid =
                        (win_surface.adapter_luid() != 0).then_some(win_surface.adapter_luid());
                    self.ffi.rebuild_for_luid(luid)?;
                    self.state.adapter_luid = self.ffi.adapter_luid();
                    let (timing, did_present) = self.try_present_once(
                        hwnd_raw,
                        &layout,
                        backdrop_rgb,
                        win_surface,
                        effective_overlay,
                        effective_sharpness,
                    )?;
                    self.state.record_presented(
                        hwnd_raw,
                        self.ffi.adapter_luid(),
                        layout,
                        backdrop_rgb,
                        surface_key,
                        did_present,
                    );
                    Ok(timing)
                }
                DeviceRecoveryAction::FallbackToCpu => {
                    self.detach();
                    Err(err)
                }
            },
            Err(err) => Err(err),
        }
    }

    fn ensure_healthy_session_for_surface(&mut self, surface_luid: u64) -> HwResult<()> {
        if !self.ffi.is_device_healthy() {
            match self.state.on_device_lost() {
                DeviceRecoveryAction::RebuildDevice => {
                    let luid = (surface_luid != 0).then_some(surface_luid);
                    self.ffi.rebuild_for_luid(luid)?;
                    self.state.adapter_luid = self.ffi.adapter_luid();
                }
                DeviceRecoveryAction::FallbackToCpu => {
                    self.detach();
                    return Err(HwError::Backend {
                        code: HRESULT_DXGI_ERROR_DEVICE_REMOVED,
                        message:
                            "D3D11/DirectComposition device lost repeatedly; falling back to CPU"
                                .to_owned(),
                    });
                }
            }
        } else if self.state.needs_adapter_rebind(surface_luid) {
            self.state.on_detach();
            self.ffi.rebuild_for_luid(Some(surface_luid))?;
            self.state.adapter_luid = self.ffi.adapter_luid();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn try_present_once(
        &mut self,
        hwnd_raw: isize,
        layout: &WinPresentLayout,
        backdrop_rgb: u32,
        surface: &WinDxgiSurface,
        hybrid_overlay: Option<HybridOverlayInput<'_>>,
        cas_sharpness: f32,
    ) -> HwResult<(GpuComposeTiming, bool)> {
        let skip_present = self.state.can_skip_surface_present(
            hwnd_raw,
            layout,
            surface.surface_seq(),
            cas_sharpness,
            hybrid_overlay.is_some(),
        );
        let dirty = ffi::SyncDirtyFlags {
            target_rebind: self.state.needs_target_rebind(hwnd_raw),
            swapchain_resize: self
                .state
                .needs_swapchain_resize(layout.swapchain_size.0, layout.swapchain_size.1),
            backdrop_clear: self.state.needs_backdrop_clear(backdrop_rgb),
            layout_update: self.state.needs_layout_update(layout),
            present_surface: !skip_present,
        };
        self.ffi.sync_and_present(
            hwnd_raw,
            dirty,
            layout,
            surface,
            hybrid_overlay,
            cas_sharpness,
            self.color_space,
        )
    }

    /// Hides the `DirectComposition` visual tree while keeping the D3D11 device warm for fast resume.
    pub fn hide(&mut self) {
        self.ffi.hide();
        self.state.on_hide();
    }

    /// Detaches the `DirectComposition` target from the current `HWND` and resets layout state.
    pub fn detach(&mut self) {
        self.ffi.detach();
        self.state.on_detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_cas_hlsl_passes_static_cs_5_0_validation() {
        validate_hybrid_cas_hlsl(HYBRID_CAS_HLSL_SOURCE)
            .expect("HLSL compute shader must satisfy all CS_5_0 & register binding invariants");
        assert_eq!(HYBRID_CAS_ENTRY_POINT, "unbezel_hybrid_cas_compose");
        assert_eq!(HYBRID_CAS_TARGET, "cs_5_0");
        assert!(
            validate_hybrid_cas_hlsl("Texture2D a; float4 f() { return a.Sample(s, 0); }").is_err(),
            "validator must catch illegal CS_5_0 `.Sample(` usage"
        );
    }

    #[test]
    fn cas_uniforms_layout_and_q10_coefficients_match_metal_parity() {
        assert_eq!(size_of::<WinCasUniforms>(), 64);

        let u_nv12 = WinCasUniforms::build(
            1920,
            1080,
            PixelFormat::Nv12,
            WinColorSpace::Bt709Studio,
            Some((30, 17, 64)),
            0.65,
        )
        .expect("NV12 BT.709 uniforms");
        assert_eq!(u_nv12.mode, 1);
        assert_eq!(u_nv12.has_mask, 1);
        assert_eq!(u_nv12.y_off, 16.0);
        assert_eq!(u_nv12.c_y, 1192.0);
        assert_eq!(u_nv12.c_rv, 1836.0);
        assert_eq!(u_nv12.c_gu, -218.0);
        assert_eq!(u_nv12.c_gv, -546.0);
        assert_eq!(u_nv12.c_bu, 2163.0);
        assert!((u_nv12.inv_scale - 1.0 / (1024.0 * 255.0)).abs() < 1e-10);
        assert!(u_nv12.cas_applied());

        let u_p010 = WinCasUniforms::build(
            3840,
            2160,
            PixelFormat::P010,
            WinColorSpace::Bt2020Studio,
            None,
            f32::NAN,
        )
        .expect("P010 BT.2020 uniforms");
        assert_eq!(u_p010.mode, 2);
        assert_eq!(u_p010.has_mask, 0);
        assert_eq!(u_p010.y_off, 64.0);
        assert_eq!(u_p010.c_rv, 1719.0);
        assert_eq!(u_p010.cas_sharpness, 0.0);
        assert!(!u_p010.cas_applied());

        // Studio-range BT.709 neutral gray (Y=126, U=128, V=128) maps close to mid-gray ~0.50.
        let gray = eval_yuv_pixel_ref(126.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0, &u_nv12);
        assert!((gray[0] - 0.5).abs() < 0.015 && (gray[0] - gray[1]).abs() < 1e-5);
        // Studio-range BT.709 reference white (Y=235, U=128, V=128) maps to ~1.0.
        let white = eval_yuv_pixel_ref(235.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0, &u_nv12);
        assert!(white.iter().all(|&c| (c - 1.0).abs() < 0.005));
        // Studio-range BT.709 reference black (Y=16, U=128, V=128) maps to 0.0.
        let black = eval_yuv_pixel_ref(16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0, &u_nv12);
        assert!(black.iter().all(|&c| c.abs() < 1e-6));

        // P010 10-bit MSB-aligned studio black (64 << 6) and white (940 << 6).
        let p010_black = eval_yuv_pixel_ref(
            (64u16 << 6) as f32 / 65_535.0,
            (512u16 << 6) as f32 / 65_535.0,
            (512u16 << 6) as f32 / 65_535.0,
            &u_p010,
        );
        assert!(p010_black.iter().all(|&c| c.abs() < 1e-4));
        let p010_white = eval_yuv_pixel_ref(
            (940u16 << 6) as f32 / 65_535.0,
            (512u16 << 6) as f32 / 65_535.0,
            (512u16 << 6) as f32 / 65_535.0,
            &u_p010,
        );
        assert!(p010_white.iter().all(|&c| (c - 1.0).abs() < 0.005));

        assert!(
            WinCasUniforms::build(
                0,
                1080,
                PixelFormat::Bgra8,
                WinColorSpace::Bt709Studio,
                None,
                0.5
            )
            .is_err()
        );
        assert!(
            WinCasUniforms::build(
                1920,
                1080,
                PixelFormat::Bgra8,
                WinColorSpace::Bt709Studio,
                Some((0, 1, 64)),
                0.5,
            )
            .is_err()
        );
    }

    #[test]
    fn hybrid_cas_preserves_mask_zero_lossless_pixels_with_zero_error_and_sharpens_video() {
        // 8x4 frame split into two 4x4 tiles: tile 0 = lossless (mask=0), tile 1 = video (mask=1).
        let (w, h) = (8u32, 4u32);
        let mut lossless_rgba = vec![0u8; (w * h * 4) as usize];
        let mut video_rgb = vec![[0.2f32, 0.2, 0.2]; (w * h) as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let idx = y * w as usize + x;
                // Distinct crisp 4:4:4 lossless pixel pattern in tile 0 (x < 4).
                lossless_rgba[idx * 4] = (x * 40 + 17) as u8;
                lossless_rgba[idx * 4 + 1] = (y * 55 + 31) as u8;
                lossless_rgba[idx * 4 + 2] = ((x + y) * 23 + 7) as u8;
                lossless_rgba[idx * 4 + 3] = 255;
                // High-contrast vertical edge inside video tile 1 (x >= 4) so CAS visibly sharpens.
                if x == 5 {
                    video_rgb[idx] = [0.75, 0.75, 0.75];
                } else if x >= 6 {
                    video_rgb[idx] = [0.35, 0.35, 0.35];
                }
            }
        }
        let mask = [0u8, 1u8]; // cols=2, rows=1, tile_size=4
        let overlay = HybridOverlayInput {
            lossless_rgba: &lossless_rgba,
            tile_mask_r8: &mask,
            mask_cols: 2,
            mask_rows: 1,
            tile_size: 4,
        };
        assert_eq!(overlay.validate_and_count(w, h).unwrap(), (1, 1));

        let unsharpened = eval_hybrid_cas_frame_ref(&video_rgb, w, h, Some(overlay), 0.0).unwrap();
        let sharpened = eval_hybrid_cas_frame_ref(&video_rgb, w, h, Some(overlay), 0.9).unwrap();

        // 1. Tile 0 (mask == 0): bit-exact 0 error even with strong CAS sharpening enabled!
        for y in 0..h as usize {
            for x in 0..4 {
                let idx = y * w as usize + x;
                let expected = [
                    lossless_rgba[idx * 4],
                    lossless_rgba[idx * 4 + 1],
                    lossless_rgba[idx * 4 + 2],
                    lossless_rgba[idx * 4 + 3],
                ];
                assert_eq!(unsharpened[idx], expected);
                assert_eq!(sharpened[idx], expected);
            }
        }

        // 2. Tile 1 (mask == 1): bright edge pixel at (5, 1) gets boosted by CAS sharpening.
        let edge_idx = w as usize + 5;
        assert!(
            sharpened[edge_idx][0] > unsharpened[edge_idx][0],
            "CAS must sharpen bright edge on video tile (unsharpened={}, sharpened={})",
            unsharpened[edge_idx][0],
            sharpened[edge_idx][0]
        );
        // Video pixels always write opaque alpha 255.
        assert_eq!(sharpened[edge_idx][3], 255);
    }

    #[test]
    fn dcomp_layout_handles_dpi_scaling_viewport_fit_and_invalid_inputs() {
        let layout = compute_dcomp_layout(
            (0.0, 47.0, 1120.0, 673.0),
            (60.0, 83.5, 1000.0, 600.0),
            1.5,
            3840,
            2160,
            0x000F_131C,
        )
        .expect("valid 150% DPI DirectComposition layout");

        assert_eq!(layout.backing_scale, 1.5);
        // Stage clip in physical px: y=round(47*1.5)=71, w=1680, h=round(673*1.5)=1010
        assert_eq!(layout.stage_clip, (0.0, 71.0, 1680.0, 1081.0));
        assert_eq!(layout.backdrop_offset, (0.0, 71.0));
        assert_eq!(layout.backdrop_scale, (840.0, 505.0));
        // Video visual in physical px: x=90, y=round(83.5*1.5)=125, w=1500, h=900
        assert_eq!(layout.video_offset, (90.0, 125.0));
        assert!((layout.video_scale.0 - (1500.0 / 3840.0)).abs() < 1e-6);
        assert!((layout.video_scale.1 - (900.0 / 2160.0)).abs() < 1e-6);
        assert_eq!(layout.swapchain_size, (3840, 2160));
        assert!((layout.backdrop_rgba[0] - 0x0F as f32 / 255.0).abs() < 1e-6);
        assert!((layout.backdrop_rgba[1] - 0x13 as f32 / 255.0).abs() < 1e-6);
        assert!((layout.backdrop_rgba[2] - 0x1C as f32 / 255.0).abs() < 1e-6);
        assert_eq!(layout.backdrop_rgba[3], 1.0);

        // Dispatch groups for 4K and odd sizes.
        assert_eq!(compute_dispatch_groups(3840, 2160), (240, 135, 1));
        assert_eq!(compute_dispatch_groups(17, 1), (2, 1, 1));

        // Invalid dimensions/NaN rejected safely.
        assert!(
            compute_dcomp_layout(
                (0.0, 0.0, 0.0, 100.0),
                (0.0, 0.0, 50.0, 50.0),
                1.0,
                1920,
                1080,
                0
            )
            .is_err()
        );
        assert!(
            compute_dcomp_layout(
                (f64::NAN, 0.0, 100.0, 100.0),
                (0.0, 0.0, 50.0, 50.0),
                1.0,
                1920,
                1080,
                0
            )
            .is_err()
        );
        assert!(
            compute_dcomp_layout(
                (0.0, 0.0, 100.0, 100.0),
                (0.0, 0.0, 50.0, 50.0),
                1.0,
                0,
                1080,
                0
            )
            .is_err()
        );
    }

    #[test]
    fn host_lifecycle_handles_attach_resize_hide_detach_and_device_lost_recovery() {
        let mut st = WinHostLifecycleState::default();
        assert_eq!(st.phase, WinHostPhase::Detached);
        assert!(st.needs_target_rebind(0x1001));
        assert!(st.needs_swapchain_resize(1920, 1080));

        let layout1 = compute_dcomp_layout(
            (0.0, 47.0, 1120.0, 673.0),
            (60.0, 80.0, 1000.0, 562.5),
            2.0,
            1920,
            1080,
            0x000F_131C,
        )
        .unwrap();
        st.record_presented(
            0x1001,
            0xABCD,
            layout1,
            0x000F_131C,
            Some((1, 0.0f32.to_bits())),
            true,
        );
        assert_eq!(st.phase, WinHostPhase::AttachedVisible);
        assert_eq!(st.presented_frames, 1);
        assert!(!st.needs_target_rebind(0x1001));
        assert!(st.needs_target_rebind(0x2002));
        assert!(!st.needs_swapchain_resize(1920, 1080));
        assert!(st.needs_swapchain_resize(3840, 2160));
        assert!(!st.needs_backdrop_clear(0x000F_131C));
        assert!(st.needs_backdrop_clear(0x0000_0000));
        assert!(!st.needs_layout_update(&layout1));
        assert!(st.needs_adapter_rebind(0x9999));
        assert!(!st.needs_adapter_rebind(0xABCD));

        // Hide preserves HWND attachment & swapchain size, forces layout refresh & clears dedup key.
        st.on_hide();
        assert_eq!(st.phase, WinHostPhase::AttachedHidden);
        assert_eq!(st.attached_hwnd, Some(0x1001));
        assert!(st.needs_layout_update(&layout1));
        assert_eq!(st.last_presented_key, None);

        // Device-lost recovery allows bounded retries then gracefully falls back to CPU.
        assert!(is_device_lost_hresult(HRESULT_DXGI_ERROR_DEVICE_REMOVED));
        assert!(is_device_lost_hresult(HRESULT_DXGI_ERROR_DEVICE_RESET));
        assert!(!is_device_lost_hresult(0));

        assert_eq!(st.on_device_lost(), DeviceRecoveryAction::RebuildDevice);
        assert_eq!(st.phase, WinHostPhase::DeviceLost);
        assert!(st.needs_target_rebind(0x1001));
        assert_eq!(st.last_presented_key, None);
        assert_eq!(st.on_device_lost(), DeviceRecoveryAction::RebuildDevice);
        assert_eq!(st.on_device_lost(), DeviceRecoveryAction::FallbackToCpu);

        // Successful present after recovery resets consecutive device-lost counter.
        st.record_presented(
            0x1001,
            0xABCD,
            layout1,
            0x000F_131C,
            Some((3, 0.0f32.to_bits())),
            true,
        );
        assert_eq!(st.consecutive_device_lost, 0);
        assert_eq!(st.presented_frames, 2);
        assert_eq!(st.on_device_lost(), DeviceRecoveryAction::RebuildDevice);
        assert_eq!(st.last_presented_key, None);

        // Detach resets HWND, swapchain, and dedup state cleanly.
        st.on_detach();
        assert_eq!(st.phase, WinHostPhase::Detached);
        assert_eq!(st.attached_hwnd, None);
        assert_eq!(st.swapchain_size, (0, 0));
        assert_eq!(st.last_presented_key, None);

        // Hybrid CAS toggle overrides sharpness to 0.0 when disabled and clamps when enabled.
        st.cas_sharpness = 0.7;
        st.hybrid_cas_enabled = true;
        assert!((st.effective_cas_sharpness(None) - 0.7).abs() < 1e-6);
        assert!((st.effective_cas_sharpness(Some(2.5)) - 1.0).abs() < 1e-6);
        assert_eq!(st.effective_cas_sharpness(Some(-1.0)), 0.0);
        assert_eq!(st.effective_cas_sharpness(Some(f32::NAN)), 0.0);
        st.hybrid_cas_enabled = false;
        assert_eq!(st.effective_cas_sharpness(Some(0.9)), 0.0);
    }

    #[test]
    fn host_lifecycle_deduplicates_unchanged_presents_and_invalidates_on_state_change() {
        let mut st = WinHostLifecycleState::default();
        let layout_1080p = compute_dcomp_layout(
            (0.0, 47.0, 1120.0, 673.0),
            (60.0, 80.0, 1000.0, 562.5),
            2.0,
            1920,
            1080,
            0x000F_131C,
        )
        .unwrap();
        let layout_4k = compute_dcomp_layout(
            (0.0, 47.0, 1120.0, 673.0),
            (60.0, 80.0, 1000.0, 562.5),
            2.0,
            3840,
            2160,
            0x000F_131C,
        )
        .unwrap();

        assert!(!st.can_skip_surface_present(0x1001, &layout_1080p, 1, 0.0, false));
        st.record_presented(
            0x1001,
            0xABCD,
            layout_1080p,
            0x000F_131C,
            Some((1, 0.0f32.to_bits())),
            true,
        );
        assert_eq!(st.presented_frames, 1);

        // Identical surface_seq + CAS sharpness skips present on static UI repaints.
        assert!(st.can_skip_surface_present(0x1001, &layout_1080p, 1, 0.0, false));
        // A layout-only sync does not increment `presented_frames` and preserves the dedup key.
        st.record_presented(
            0x1001,
            0xABCD,
            layout_1080p,
            0x000F_131C,
            Some((1, 0.0f32.to_bits())),
            false,
        );
        assert_eq!(st.presented_frames, 1);

        // Any change in surface_seq, CAS sharpness, hybrid overlay, HWND, or swapchain size forces present.
        assert!(!st.can_skip_surface_present(0x1001, &layout_1080p, 2, 0.0, false));
        assert!(!st.can_skip_surface_present(0x1001, &layout_1080p, 1, 0.5, false));
        assert!(!st.can_skip_surface_present(0x1001, &layout_1080p, 1, 0.0, true));
        assert!(!st.can_skip_surface_present(0x2002, &layout_1080p, 1, 0.0, false));
        assert!(!st.can_skip_surface_present(0x1001, &layout_4k, 1, 0.0, false));

        // Hybrid overlay frames never populate a dedup key.
        st.record_presented(0x1001, 0xABCD, layout_1080p, 0x000F_131C, None, true);
        assert_eq!(st.presented_frames, 2);
        assert!(!st.can_skip_surface_present(0x1001, &layout_1080p, 1, 0.0, false));

        // Hide, device-lost, and detach all clear the dedup key.
        st.record_presented(
            0x1001,
            0xABCD,
            layout_1080p,
            0x000F_131C,
            Some((3, 0.25f32.to_bits())),
            true,
        );
        assert!(st.can_skip_surface_present(0x1001, &layout_1080p, 3, 0.25, false));
        st.on_hide();
        assert!(!st.can_skip_surface_present(0x1001, &layout_1080p, 3, 0.25, false));

        st.record_presented(
            0x1001,
            0xABCD,
            layout_1080p,
            0x000F_131C,
            Some((4, 0.25f32.to_bits())),
            true,
        );
        let _ = st.on_device_lost();
        assert!(!st.can_skip_surface_present(0x1001, &layout_1080p, 4, 0.25, false));

        st.record_presented(
            0x1001,
            0xABCD,
            layout_1080p,
            0x000F_131C,
            Some((5, 0.25f32.to_bits())),
            true,
        );
        st.on_detach();
        assert!(!st.can_skip_surface_present(0x1001, &layout_1080p, 5, 0.25, false));
    }

    #[test]
    fn hybrid_overlay_input_validation_rejects_short_or_zero_inputs() {
        let valid_rgba = vec![0u8; 8 * 4 * 4];
        let valid_mask = [0u8, 1u8];

        // Short lossless RGBA buffer rejected.
        let short_rgba = HybridOverlayInput {
            lossless_rgba: &valid_rgba[..16],
            tile_mask_r8: &valid_mask,
            mask_cols: 2,
            mask_rows: 1,
            tile_size: 4,
        };
        assert!(short_rgba.validate_and_count(8, 4).is_err());

        // Short R8UI tile mask rejected.
        let short_mask = HybridOverlayInput {
            lossless_rgba: &valid_rgba,
            tile_mask_r8: &valid_mask[..1],
            mask_cols: 2,
            mask_rows: 1,
            tile_size: 4,
        };
        assert!(short_mask.validate_and_count(8, 4).is_err());

        // Zero tile_size rejected.
        let zero_tile = HybridOverlayInput {
            lossless_rgba: &valid_rgba,
            tile_mask_r8: &valid_mask,
            mask_cols: 2,
            mask_rows: 1,
            tile_size: 0,
        };
        assert!(zero_tile.validate_and_count(8, 4).is_err());

        // Color spaces cover all 6 profiles cleanly.
        for cs in [
            WinColorSpace::Bt709Studio,
            WinColorSpace::Bt709Full,
            WinColorSpace::Bt2020Studio,
            WinColorSpace::Bt2020Full,
            WinColorSpace::Bt601Studio,
            WinColorSpace::Bt601Full,
        ] {
            let u = WinCasUniforms::build(64, 64, PixelFormat::Nv12, cs, None, 0.4).unwrap();
            assert_eq!(u.y_off, if cs.is_full_range() { 0.0 } else { 16.0 });
            assert_eq!(u.c_y, if cs.is_full_range() { 1024.0 } else { 1192.0 });
        }

        // Verify legacy D3D11 VideoProcessor color space bitfield encoding for BT.601/709/2020 & studio/full.
        assert_eq!(
            WinColorSpace::Bt601Studio.d3d11_vp_input_color_space_bitfield(),
            1 << 4
        );
        assert_eq!(
            WinColorSpace::Bt601Full.d3d11_vp_input_color_space_bitfield(),
            2 << 4
        );
        assert_eq!(
            WinColorSpace::Bt709Studio.d3d11_vp_input_color_space_bitfield(),
            (1 << 2) | (1 << 4)
        );
        assert_eq!(
            WinColorSpace::Bt709Full.d3d11_vp_input_color_space_bitfield(),
            (1 << 2) | (2 << 4)
        );
        assert_eq!(
            WinColorSpace::Bt2020Studio.d3d11_vp_input_color_space_bitfield(),
            (1 << 2) | (1 << 4)
        );
        assert_eq!(
            WinColorSpace::Bt2020Full.d3d11_vp_input_color_space_bitfield(),
            (1 << 2) | (2 << 4)
        );
    }
}
