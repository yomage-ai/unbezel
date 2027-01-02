//! Cross-platform zero-copy native GPU video surface presentation host.
//!
//! Unifies macOS (`CALayer` + `IOSurface` + `Metal`, [`crate::MacVideoLayerHost`]) and Windows
//! (`DirectComposition` + `D3D11` + `IDXGISwapChain1`, `WinVideoLayerHost`) behind a single safe
//! Rust interface with runtime capability probing, attach/sync/hide/detach lifecycle control,
//! and optional GPU hybrid `R8UI` tile mask + AMD `FidelityFX` CAS compositing.

use std::fmt;

use raw_window_handle::{RawWindowHandle, WindowHandle};

#[cfg(not(target_os = "windows"))]
use crate::error::HwError;
use crate::error::HwResult;
use crate::types::{FrameSurface, GpuComposeTiming};
#[cfg(not(target_os = "windows"))]
use crate::win_present::CAS_ACTIVE_EPSILON;
use crate::win_present::{
    HybridOverlayInput, is_windows_gpu_present_available, sanitize_cas_sharpness,
};

#[cfg(target_os = "macos")]
use crate::mac::{MacMetalSurfacePresenter, MacVideoLayerHost};

#[cfg(target_os = "windows")]
use crate::win_present::WinVideoLayerHost;

/// Runtime capability report for native zero-copy GPU surface presentation on the current host OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeVideoSurfaceCapabilities {
    /// `true` when this host OS has a live zero-copy native compositor backend available.
    pub supported_on_platform: bool,
    /// Human-readable backend identifier for diagnostics and telemetry.
    pub backend_name: &'static str,
    /// `true` when single-pass GPU `R8UI` lossless tile mask + `FidelityFX` CAS is available.
    pub supports_hybrid_cas: bool,
    /// `true` when `RawWindowHandle::AppKit` (`NSView`) handles are supported.
    pub supports_appkit_handle: bool,
    /// `true` when `RawWindowHandle::Win32` (`HWND`) handles are supported.
    pub supports_win32_handle: bool,
    /// `true` when `RawWindowHandle::UiKit` (`UIView` / `CAMetalLayer`) handles are supported.
    pub supports_uikit_handle: bool,
    /// `true` when `RawWindowHandle::AndroidNdk` (`ANativeWindow`) handles are supported.
    pub supports_android_ndk_handle: bool,
}

impl NativeVideoSurfaceCapabilities {
    /// Returns `true` when `raw` matches a window handle family supported by this backend.
    pub const fn matches_raw_window_handle(self, raw: RawWindowHandle) -> bool {
        if !self.supported_on_platform {
            return false;
        }
        match raw {
            RawWindowHandle::AppKit(_) => self.supports_appkit_handle,
            RawWindowHandle::Win32(_) => self.supports_win32_handle,
            RawWindowHandle::UiKit(_) => self.supports_uikit_handle,
            RawWindowHandle::AndroidNdk(_) => self.supports_android_ndk_handle,
            _ => false,
        }
    }
}

enum PlatformHost {
    #[cfg(target_os = "macos")]
    Mac {
        host: Option<MacVideoLayerHost>,
        metal: Option<MacMetalSurfacePresenter>,
        hybrid_cas_enabled: bool,
        cas_sharpness: f32,
        visible: bool,
    },
    #[cfg(target_os = "windows")]
    Windows(WinVideoLayerHost),
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[allow(dead_code)]
    Unsupported,
}

/// Cross-platform safe zero-copy GPU video surface presenter unifying macOS `CALayer` and Windows
/// `DirectComposition` behind a single window-handle API.
pub struct NativeVideoSurfaceHost {
    inner: PlatformHost,
}

impl fmt::Debug for NativeVideoSurfaceHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeVideoSurfaceHost")
            .field("backend_name", &self.backend_name())
            .field("visible", &self.is_visible())
            .field("hybrid_cas_enabled", &self.hybrid_cas_enabled())
            .field("cas_sharpness", &self.cas_sharpness())
            .finish_non_exhaustive()
    }
}

impl NativeVideoSurfaceHost {
    /// Probes native zero-copy GPU surface presentation capabilities on the current host OS.
    pub fn capabilities() -> NativeVideoSurfaceCapabilities {
        #[cfg(target_os = "macos")]
        {
            NativeVideoSurfaceCapabilities {
                supported_on_platform: true,
                backend_name: "macOS CALayer + Metal",
                supports_hybrid_cas: true,
                supports_appkit_handle: true,
                supports_win32_handle: false,
                supports_uikit_handle: false,
                supports_android_ndk_handle: false,
            }
        }
        #[cfg(target_os = "windows")]
        {
            let supported = is_windows_gpu_present_available();
            NativeVideoSurfaceCapabilities {
                supported_on_platform: supported,
                backend_name: "Windows DirectComposition + D3D11",
                supports_hybrid_cas: supported,
                supports_appkit_handle: false,
                supports_win32_handle: supported,
                supports_uikit_handle: false,
                supports_android_ndk_handle: false,
            }
        }
        #[cfg(target_os = "ios")]
        {
            let _ = is_windows_gpu_present_available();
            NativeVideoSurfaceCapabilities {
                supported_on_platform: true,
                backend_name: "iOS CAMetalLayer + Metal",
                supports_hybrid_cas: true,
                supports_appkit_handle: false,
                supports_win32_handle: false,
                supports_uikit_handle: true,
                supports_android_ndk_handle: false,
            }
        }
        #[cfg(target_os = "android")]
        {
            let _ = is_windows_gpu_present_available();
            NativeVideoSurfaceCapabilities {
                supported_on_platform: true,
                backend_name: "Android ANativeWindow + EGL/GLES3",
                supports_hybrid_cas: true,
                supports_appkit_handle: false,
                supports_win32_handle: false,
                supports_uikit_handle: false,
                supports_android_ndk_handle: true,
            }
        }
        #[cfg(not(any(
            target_os = "macos",
            target_os = "windows",
            target_os = "ios",
            target_os = "android"
        )))]
        {
            let _ = is_windows_gpu_present_available();
            NativeVideoSurfaceCapabilities {
                supported_on_platform: false,
                backend_name: "unsupported",
                supports_hybrid_cas: false,
                supports_appkit_handle: false,
                supports_win32_handle: false,
                supports_uikit_handle: false,
                supports_android_ndk_handle: false,
            }
        }
    }

    /// Returns `true` when zero-copy native GPU presentation is available on this host.
    pub fn is_supported() -> bool {
        Self::capabilities().supported_on_platform
    }

    /// Returns `true` when `window_handle` belongs to a windowing system supported by this host.
    pub fn supports_window_handle(window_handle: WindowHandle<'_>) -> bool {
        Self::supports_raw_window_handle(window_handle.as_raw())
    }

    /// Returns `true` when `raw` belongs to a windowing system supported by this host.
    pub fn supports_raw_window_handle(raw: RawWindowHandle) -> bool {
        Self::capabilities().matches_raw_window_handle(raw)
    }

    /// Constructs a detached native GPU video layer host for the current operating system.
    pub fn new() -> HwResult<Self> {
        #[cfg(target_os = "macos")]
        {
            let _ = is_windows_gpu_present_available();
            let host = MacVideoLayerHost::new()?;
            Ok(Self {
                inner: PlatformHost::Mac {
                    host: Some(host),
                    metal: None,
                    hybrid_cas_enabled: true,
                    cas_sharpness: 0.0,
                    visible: false,
                },
            })
        }
        #[cfg(target_os = "windows")]
        {
            let host = WinVideoLayerHost::new()?;
            Ok(Self {
                inner: PlatformHost::Windows(host),
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (is_windows_gpu_present_available(), CAS_ACTIVE_EPSILON);
            Err(HwError::Unsupported(
                "native zero-copy GPU video presentation is only supported on macOS and Windows"
                    .to_owned(),
            ))
        }
    }

    /// Human-readable backend name for diagnostics and telemetry.
    pub const fn backend_name(&self) -> &'static str {
        match &self.inner {
            #[cfg(target_os = "macos")]
            PlatformHost::Mac { .. } => "macOS CALayer + Metal",
            #[cfg(target_os = "windows")]
            PlatformHost::Windows(_) => "Windows DirectComposition + D3D11",
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            PlatformHost::Unsupported => "unsupported",
        }
    }

    /// Enables or disables GPU hybrid `R8UI` tile mask + `FidelityFX` CAS compositing.
    pub fn set_hybrid_cas_enabled(&mut self, enabled: bool) {
        match &mut self.inner {
            #[cfg(target_os = "macos")]
            PlatformHost::Mac {
                hybrid_cas_enabled, ..
            } => *hybrid_cas_enabled = enabled,
            #[cfg(target_os = "windows")]
            PlatformHost::Windows(host) => host.set_hybrid_cas_enabled(enabled),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            PlatformHost::Unsupported => {
                let _ = enabled;
            }
        }
    }

    /// Returns whether GPU hybrid mask + CAS compositing is enabled on this host.
    pub const fn hybrid_cas_enabled(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "macos")]
            PlatformHost::Mac {
                hybrid_cas_enabled, ..
            } => *hybrid_cas_enabled,
            #[cfg(target_os = "windows")]
            PlatformHost::Windows(host) => host.hybrid_cas_enabled(),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            PlatformHost::Unsupported => false,
        }
    }

    /// Configures default `FidelityFX` CAS sharpness (`0.0..=1.0`, `0.0` disables CAS).
    pub fn set_cas_sharpness(&mut self, sharpness: f32) {
        let clamped = sanitize_cas_sharpness(sharpness);
        match &mut self.inner {
            #[cfg(target_os = "macos")]
            PlatformHost::Mac { cas_sharpness, .. } => *cas_sharpness = clamped,
            #[cfg(target_os = "windows")]
            PlatformHost::Windows(host) => host.set_cas_sharpness(clamped),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            PlatformHost::Unsupported => {
                let _ = clamped;
            }
        }
    }

    /// Returns the currently configured `FidelityFX` CAS sharpness (`0.0..=1.0`).
    pub const fn cas_sharpness(&self) -> f32 {
        match &self.inner {
            #[cfg(target_os = "macos")]
            PlatformHost::Mac { cas_sharpness, .. } => *cas_sharpness,
            #[cfg(target_os = "windows")]
            PlatformHost::Windows(host) => host.cas_sharpness(),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            PlatformHost::Unsupported => 0.0,
        }
    }

    /// Returns `true` when the native compositor layer is currently visible.
    pub const fn is_visible(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "macos")]
            PlatformHost::Mac { visible, .. } => *visible,
            #[cfg(target_os = "windows")]
            PlatformHost::Windows(host) => host.is_visible(),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            PlatformHost::Unsupported => false,
        }
    }

    /// Attaches (if needed) to `window_handle`, syncs stage backdrop (`stage_rect`) and video
    /// surface placement (`video_rect`) in top-left logical coordinates scaled by `backing_scale`,
    /// and presents `surface` zero-copy with zero CPU pixel readback.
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
        match &mut self.inner {
            #[cfg(target_os = "macos")]
            PlatformHost::Mac {
                host,
                metal,
                hybrid_cas_enabled,
                cas_sharpness,
                visible,
            } => {
                if host.is_none() {
                    *host = Some(MacVideoLayerHost::new()?);
                }
                let layer = host
                    .as_mut()
                    .ok_or_else(|| HwError::Surface("macOS CALayer host unavailable".to_owned()))?;
                if *hybrid_cas_enabled && *cas_sharpness > CAS_ACTIVE_EPSILON {
                    if metal.is_none() {
                        *metal = Some(MacMetalSurfacePresenter::new()?);
                    }
                    if let Some(ref presenter) = *metal {
                        let (composed, _) = presenter.compose_hybrid_cas_to_surface(
                            surface,
                            None,
                            None,
                            *cas_sharpness,
                        )?;
                        layer.sync_surface(
                            window_handle,
                            stage_rect,
                            video_rect,
                            backing_scale,
                            &composed,
                            backdrop_rgb,
                        )?;
                        *visible = true;
                        return Ok(());
                    }
                }
                layer.sync_surface(
                    window_handle,
                    stage_rect,
                    video_rect,
                    backing_scale,
                    surface,
                    backdrop_rgb,
                )?;
                *visible = true;
                Ok(())
            }
            #[cfg(target_os = "windows")]
            PlatformHost::Windows(host) => host.sync_surface(
                window_handle,
                stage_rect,
                video_rect,
                backing_scale,
                surface,
                backdrop_rgb,
            ),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            PlatformHost::Unsupported => {
                let _ = (
                    window_handle,
                    stage_rect,
                    video_rect,
                    backing_scale,
                    surface,
                    backdrop_rgb,
                );
                Err(HwError::Unsupported(
                    "native GPU surface presentation unsupported on this OS".to_owned(),
                ))
            }
        }
    }

    /// Presents `surface` zero-copy with optional single-pass GPU `R8UI` lossless tile mask
    /// compositing and AMD `FidelityFX` CAS sharpening.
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
        let sharpness = sanitize_cas_sharpness(cas_sharpness);
        match &mut self.inner {
            #[cfg(target_os = "macos")]
            PlatformHost::Mac {
                host,
                metal,
                hybrid_cas_enabled,
                visible,
                ..
            } => {
                if host.is_none() {
                    *host = Some(MacVideoLayerHost::new()?);
                }
                let layer = host
                    .as_mut()
                    .ok_or_else(|| HwError::Surface("macOS CALayer host unavailable".to_owned()))?;
                let effective_overlay = if *hybrid_cas_enabled {
                    hybrid_overlay
                } else {
                    None
                };
                let effective_sharpness = if *hybrid_cas_enabled { sharpness } else { 0.0 };
                if effective_overlay.is_some() || effective_sharpness > CAS_ACTIVE_EPSILON {
                    if metal.is_none() {
                        *metal = Some(MacMetalSurfacePresenter::new()?);
                    }
                    let presenter = metal.as_ref().ok_or_else(|| {
                        HwError::Surface("Metal presenter unavailable".to_owned())
                    })?;
                    let (lossless, mask) = match effective_overlay {
                        Some(ov) => (
                            Some(ov.lossless_rgba),
                            Some((ov.tile_mask_r8, ov.mask_cols, ov.mask_rows, ov.tile_size)),
                        ),
                        None => (None, None),
                    };
                    let (composed, timing) = presenter.compose_hybrid_cas_to_surface(
                        surface,
                        lossless,
                        mask,
                        effective_sharpness,
                    )?;
                    layer.sync_surface(
                        window_handle,
                        stage_rect,
                        video_rect,
                        backing_scale,
                        &composed,
                        backdrop_rgb,
                    )?;
                    *visible = true;
                    Ok(timing)
                } else {
                    layer.sync_surface(
                        window_handle,
                        stage_rect,
                        video_rect,
                        backing_scale,
                        surface,
                        backdrop_rgb,
                    )?;
                    *visible = true;
                    Ok(GpuComposeTiming {
                        width: surface.width(),
                        height: surface.height(),
                        surface_id: surface.iosurface_id().unwrap_or(0),
                        zero_copy: surface.is_zero_copy_gpu(),
                        ..GpuComposeTiming::default()
                    })
                }
            }
            #[cfg(target_os = "windows")]
            PlatformHost::Windows(host) => host.sync_surface_with_hybrid_cas(
                window_handle,
                stage_rect,
                video_rect,
                backing_scale,
                surface,
                backdrop_rgb,
                hybrid_overlay,
                sharpness,
            ),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            PlatformHost::Unsupported => {
                let _ = (
                    window_handle,
                    stage_rect,
                    video_rect,
                    backing_scale,
                    surface,
                    backdrop_rgb,
                    hybrid_overlay,
                    sharpness,
                );
                Err(HwError::Unsupported(
                    "native GPU surface presentation unsupported on this OS".to_owned(),
                ))
            }
        }
    }

    /// Hides the native compositor layer and releases any currently displayed GPU surface handle.
    pub fn hide(&mut self) {
        match &mut self.inner {
            #[cfg(target_os = "macos")]
            PlatformHost::Mac { host, visible, .. } => {
                if let Some(ref mut layer) = *host {
                    layer.hide();
                }
                *visible = false;
            }
            #[cfg(target_os = "windows")]
            PlatformHost::Windows(host) => host.hide(),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            PlatformHost::Unsupported => {}
        }
    }

    /// Hides and detaches the native compositor tree from its window handle.
    pub fn detach(&mut self) {
        match &mut self.inner {
            #[cfg(target_os = "macos")]
            PlatformHost::Mac {
                host,
                metal,
                visible,
                ..
            } => {
                if let Some(mut layer) = host.take() {
                    layer.hide();
                }
                if let Some(ref presenter) = *metal {
                    presenter.flush();
                }
                *visible = false;
            }
            #[cfg(target_os = "windows")]
            PlatformHost::Windows(host) => host.detach(),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            PlatformHost::Unsupported => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroIsize;
    use std::ptr::NonNull;

    use raw_window_handle::{AppKitWindowHandle, Win32WindowHandle};

    use super::*;

    #[test]
    fn native_video_surface_capabilities_match_target_platform() {
        let caps = NativeVideoSurfaceHost::capabilities();
        let fake_appkit = RawWindowHandle::AppKit(AppKitWindowHandle::new(NonNull::dangling()));
        let fake_win32 = RawWindowHandle::Win32(Win32WindowHandle::new(
            NonZeroIsize::new(0x1234).expect("non-zero hwnd"),
        ));

        #[cfg(target_os = "macos")]
        {
            assert!(caps.supported_on_platform);
            assert!(caps.supports_hybrid_cas);
            assert!(caps.supports_appkit_handle);
            assert!(!caps.supports_win32_handle);
            assert!(caps.matches_raw_window_handle(fake_appkit));
            assert!(!caps.matches_raw_window_handle(fake_win32));
            assert!(NativeVideoSurfaceHost::is_supported());
        }
        #[cfg(target_os = "windows")]
        {
            assert_eq!(caps.backend_name, "Windows DirectComposition + D3D11");
            assert!(!caps.supports_appkit_handle);
            assert!(!caps.matches_raw_window_handle(fake_appkit));
            assert_eq!(
                caps.matches_raw_window_handle(fake_win32),
                caps.supported_on_platform
            );
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            assert!(!caps.supported_on_platform);
            assert!(!caps.matches_raw_window_handle(fake_appkit));
            assert!(!caps.matches_raw_window_handle(fake_win32));
            assert!(NativeVideoSurfaceHost::new().is_err());
        }
    }

    #[test]
    fn capabilities_handle_matching_logic_works_for_both_platforms() {
        let win_caps = NativeVideoSurfaceCapabilities {
            supported_on_platform: true,
            backend_name: "Windows DirectComposition + D3D11",
            supports_hybrid_cas: true,
            supports_appkit_handle: false,
            supports_win32_handle: true,
            supports_uikit_handle: false,
            supports_android_ndk_handle: false,
        };
        let mac_caps = NativeVideoSurfaceCapabilities {
            supported_on_platform: true,
            backend_name: "macOS CALayer + Metal",
            supports_hybrid_cas: true,
            supports_appkit_handle: true,
            supports_win32_handle: false,
            supports_uikit_handle: false,
            supports_android_ndk_handle: false,
        };
        let ios_caps = NativeVideoSurfaceCapabilities {
            supported_on_platform: true,
            backend_name: "iOS CAMetalLayer + Metal",
            supports_hybrid_cas: true,
            supports_appkit_handle: false,
            supports_win32_handle: false,
            supports_uikit_handle: true,
            supports_android_ndk_handle: false,
        };
        let android_caps = NativeVideoSurfaceCapabilities {
            supported_on_platform: true,
            backend_name: "Android ANativeWindow + EGL/GLES3",
            supports_hybrid_cas: true,
            supports_appkit_handle: false,
            supports_win32_handle: false,
            supports_uikit_handle: false,
            supports_android_ndk_handle: true,
        };
        let fake_appkit = RawWindowHandle::AppKit(AppKitWindowHandle::new(NonNull::dangling()));
        let fake_win32 = RawWindowHandle::Win32(Win32WindowHandle::new(
            NonZeroIsize::new(0x5678).expect("non-zero hwnd"),
        ));
        let fake_uikit = RawWindowHandle::UiKit(raw_window_handle::UiKitWindowHandle::new(
            NonNull::dangling(),
        ));
        let fake_android = RawWindowHandle::AndroidNdk(
            raw_window_handle::AndroidNdkWindowHandle::new(NonNull::dangling()),
        );

        assert!(win_caps.matches_raw_window_handle(fake_win32));
        assert!(!win_caps.matches_raw_window_handle(fake_appkit));
        assert!(mac_caps.matches_raw_window_handle(fake_appkit));
        assert!(!mac_caps.matches_raw_window_handle(fake_win32));
        assert!(ios_caps.matches_raw_window_handle(fake_uikit));
        assert!(!ios_caps.matches_raw_window_handle(fake_android));
        assert!(android_caps.matches_raw_window_handle(fake_android));
        assert!(!android_caps.matches_raw_window_handle(fake_uikit));
    }
}
