//! Adaptive display resolution and DPI profile negotiation with guaranteed RAII restoration.
//!
//! Queries native/scaled OS display modes, picks the closest safe aspect/DPI-friendly mode
//! within tolerance (never attempting unsupported modes), records the true original mode per
//! display, and unconditionally restores it on [`DisplayProfileGuard`] drop or via
//! [`restore_display_profile`].
//!
//! All OS-specific `unsafe` FFI lives inside `mac` and `win`; this module is 100% safe Rust.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

/// Minimum safe desktop logical/pixel width allowed during adaptive resolution negotiation.
pub const MIN_SAFE_DISPLAY_WIDTH: u32 = 640;
/// Minimum safe desktop logical/pixel height allowed during adaptive resolution negotiation.
pub const MIN_SAFE_DISPLAY_HEIGHT: u32 = 480;
/// Default tolerated relative aspect-ratio difference (`15%`).
pub const DEFAULT_MAX_ASPECT_ERROR: f32 = 0.15;
/// Default tolerated relative logical dimension difference (`50%`).
pub const DEFAULT_MAX_SIZE_ERROR: f32 = 0.50;

/// Describes a single OS-advertised display mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayModeInfo {
    /// Logical desktop width (macOS points; Windows logical pixels = `pixel_width / scale_factor`).
    pub logical_width: u32,
    /// Logical desktop height (macOS points; Windows logical pixels = `pixel_height / scale_factor`).
    pub logical_height: u32,
    /// Backing framebuffer pixel width (`logical_width * scale_factor` on Retina `HiDPI` modes).
    pub pixel_width: u32,
    /// Backing framebuffer pixel height (`logical_height * scale_factor` on Retina `HiDPI` modes).
    pub pixel_height: u32,
    /// Effective display scale factor (e.g. `1.0`, `1.5`, `2.0`).
    pub scale_factor: f32,
    /// Refresh rate in Hz (`0.0` when variable/unspecified by the OS).
    pub refresh_hz: f64,
    /// Whether the OS marks this mode usable for desktop GUI output.
    pub usable_for_desktop: bool,
    /// Opaque index into the OS-enumerated mode list.
    pub mode_index: usize,
}

impl DisplayModeInfo {
    /// Returns `true` if `self` and `other` represent the same logical & backing geometry.
    pub fn same_geometry(&self, other: &Self) -> bool {
        self.logical_width == other.logical_width
            && self.logical_height == other.logical_height
            && self.pixel_width == other.pixel_width
            && self.pixel_height == other.pixel_height
    }
}

/// Target profile parameters for adaptive display mode negotiation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayProfileTarget {
    /// Desired logical width on the controlled display.
    pub target_width: u32,
    /// Desired logical height on the controlled display.
    pub target_height: u32,
    /// Desired DPI/`HiDPI` scale factor (e.g. `1.0` or `2.0`).
    pub target_scale: f32,
    /// Maximum tolerated relative aspect-ratio difference (default `0.15`).
    pub max_aspect_error: f32,
    /// Maximum tolerated relative dimension difference per axis (default `0.50`).
    pub max_size_error: f32,
}

impl DisplayProfileTarget {
    /// Constructs a target profile with safe default aspect and size tolerances.
    pub fn new(target_width: u32, target_height: u32, target_scale: f32) -> Self {
        Self {
            target_width,
            target_height,
            target_scale: if target_scale.is_finite() && target_scale > 0.0 {
                target_scale.clamp(0.5, 4.0)
            } else {
                1.0
            },
            max_aspect_error: DEFAULT_MAX_ASPECT_ERROR,
            max_size_error: DEFAULT_MAX_SIZE_ERROR,
        }
    }
}

/// Summary of the original vs applied display mode produced by negotiation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayProfileChange {
    /// Resolved OS display identifier (`0` maps to primary display).
    pub display_id: u32,
    /// Original mode recorded before Unbezel changed this display.
    pub original: DisplayModeInfo,
    /// Active mode after negotiation (`original` if no better safe mode was needed).
    pub applied: DisplayModeInfo,
    /// `true` if the OS display mode was actually switched.
    pub changed: bool,
}

/// Pure mode selector choosing the closest safe aspect/DPI-friendly OS mode within tolerance.
///
/// Only selects from `modes` advertised by the OS—never synthesizes unsupported modes, rejects
/// non-GUI or sub-VGA modes (`< 640×480`), and avoids unnecessary refresh-rate drops when an
/// equivalent mode at `>= 50 Hz` exists.
pub fn select_best_display_mode(
    modes: &[DisplayModeInfo],
    current: DisplayModeInfo,
    target: DisplayProfileTarget,
) -> Option<DisplayModeInfo> {
    if target.target_width < MIN_SAFE_DISPLAY_WIDTH
        || target.target_height < MIN_SAFE_DISPLAY_HEIGHT
        || !target.target_scale.is_finite()
        || target.target_scale <= 0.0
    {
        return None;
    }

    let target_w = f64::from(target.target_width);
    let target_h = f64::from(target.target_height);
    let target_aspect = target_w / target_h;
    let target_scale = f64::from(target.target_scale);
    let max_aspect_err = f64::from(target.max_aspect_error.max(0.01));
    let max_size_err = f64::from(target.max_size_error.max(0.05));

    let current_is_high_refresh = current.refresh_hz >= 50.0;
    let has_safe_refresh_candidate = modes.iter().any(|m| {
        mode_within_tolerance(m, target_w, target_h, target_aspect, max_aspect_err, max_size_err)
            && (m.refresh_hz <= 0.0 || m.refresh_hz >= 50.0)
    });

    let mut best: Option<(f64, DisplayModeInfo)> = None;
    for &mode in modes {
        if !mode_within_tolerance(
            &mode,
            target_w,
            target_h,
            target_aspect,
            max_aspect_err,
            max_size_err,
        ) {
            continue;
        }
        if current_is_high_refresh
            && has_safe_refresh_candidate
            && mode.refresh_hz > 0.0
            && mode.refresh_hz < 50.0
        {
            continue;
        }

        let mw = f64::from(mode.logical_width);
        let mh = f64::from(mode.logical_height);
        let aspect_err = ((mw / mh) - target_aspect).abs() / target_aspect;
        let w_err = (mw - target_w).abs() / target_w;
        let h_err = (mh - target_h).abs() / target_h;
        let scale_err = (f64::from(mode.scale_factor) - target_scale).abs() / target_scale.max(1.0);
        let hidpi_penalty = if target_scale >= 1.5 && mode.scale_factor < 1.5 {
            0.35
        } else {
            0.0
        };
        let refresh_penalty = if current.refresh_hz > 1.0 && mode.refresh_hz > 1.0 {
            let drop = (current.refresh_hz - mode.refresh_hz).max(0.0) / current.refresh_hz;
            0.25 * drop
        } else {
            0.0
        };

        let score = 4.0 * aspect_err + 1.5 * (w_err + h_err) + 0.5 * scale_err + hidpi_penalty + refresh_penalty;
        if best.is_none_or(|(best_score, _)| score < best_score) {
            best = Some((score, mode));
        }
    }

    best.map(|(_, mode)| mode)
}

fn mode_within_tolerance(
    mode: &DisplayModeInfo,
    target_w: f64,
    target_h: f64,
    target_aspect: f64,
    max_aspect_err: f64,
    max_size_err: f64,
) -> bool {
    if !mode.usable_for_desktop
        || mode.logical_width < MIN_SAFE_DISPLAY_WIDTH
        || mode.logical_height < MIN_SAFE_DISPLAY_HEIGHT
        || mode.pixel_width < MIN_SAFE_DISPLAY_WIDTH
        || mode.pixel_height < MIN_SAFE_DISPLAY_HEIGHT
    {
        return false;
    }
    let mw = f64::from(mode.logical_width);
    let mh = f64::from(mode.logical_height);
    let aspect_err = ((mw / mh) - target_aspect).abs() / target_aspect;
    let w_err = (mw - target_w).abs() / target_w;
    let h_err = (mh - target_h).abs() / target_h;
    aspect_err <= max_aspect_err && w_err <= max_size_err && h_err <= max_size_err
}

#[derive(Debug)]
enum SavedOriginalMode {
    #[cfg(target_os = "macos")]
    Mac(crate::mac::workspace::MacSavedDisplayMode),
    #[cfg(target_os = "windows")]
    Win(Box<crate::win::workspace::WinSavedDisplayMode>),
    #[cfg(test)]
    Mock {
        restored: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
}

impl SavedOriginalMode {
    fn restore(self) -> Result<(), String> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Mac(saved) => saved.restore(),
            #[cfg(target_os = "windows")]
            Self::Win(saved) => saved.restore(),
            #[cfg(test)]
            Self::Mock { restored } => {
                restored.store(true, std::sync::atomic::Ordering::Release);
                Ok(())
            }
        }
    }
}

#[derive(Debug)]
struct ActiveOverrideEntry {
    original_info: DisplayModeInfo,
    saved: SavedOriginalMode,
    ref_count: usize,
}

static ACTIVE_OVERRIDES: OnceLock<Mutex<HashMap<u32, ActiveOverrideEntry>>> = OnceLock::new();

fn active_overrides() -> &'static Mutex<HashMap<u32, ActiveOverrideEntry>> {
    ACTIVE_OVERRIDES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Lists all safe desktop-usable OS display modes advertised for `display_id` (`0` = primary).
pub fn list_display_modes(display_id: u32) -> Result<Vec<DisplayModeInfo>, String> {
    #[cfg(target_os = "macos")]
    {
        crate::mac::workspace::list_display_modes(display_id)
    }
    #[cfg(target_os = "windows")]
    {
        crate::win::workspace::list_display_modes(display_id)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = display_id;
        Err("list_display_modes is only supported on macOS and Windows".to_owned())
    }
}

/// Negotiates and applies the closest safe display mode for `display_id` (`0` = primary display)
/// matching `(target_w, target_h, scale)`.
///
/// Returns a [`DisplayProfileGuard`] whose `Drop` unconditionally restores the original display
/// mode on disconnect or panic. If the display is already at the best safe mode (or no safe mode
/// falls within tolerance), no OS mode switch is performed and `guard.change().changed == false`.
pub fn negotiate_display_profile(
    display_id: u32,
    target_w: u32,
    target_h: u32,
    scale: f32,
) -> Result<DisplayProfileGuard, String> {
    DisplayProfileGuard::negotiate(display_id, DisplayProfileTarget::new(target_w, target_h, scale))
}

/// Immediately restores every display currently overridden by [`negotiate_display_profile`].
///
/// Any existing [`DisplayProfileGuard`] instances become clean no-ops on drop so original modes
/// are never restored twice.
pub fn restore_display_profile() -> Result<(), String> {
    let entries: Vec<(u32, ActiveOverrideEntry)> = {
        let mut map = active_overrides()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.drain().collect()
    };

    let mut first_err: Option<String> = None;
    for (display_id, entry) in entries {
        if let Err(err) = entry.saved.restore()
            && first_err.is_none()
        {
            first_err = Some(format!("restore display {display_id} failed: {err}"));
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// RAII guard preserving a display's original OS mode and restoring it on drop or disconnect.
#[derive(Debug)]
pub struct DisplayProfileGuard {
    change: DisplayProfileChange,
    owns_override: bool,
}

impl DisplayProfileGuard {
    /// Negotiates and applies the closest safe display mode matching `target` on `display_id`
    /// (`0` = primary display).
    pub fn negotiate(display_id: u32, target: DisplayProfileTarget) -> Result<Self, String> {
        if target.target_width < MIN_SAFE_DISPLAY_WIDTH
            || target.target_height < MIN_SAFE_DISPLAY_HEIGHT
        {
            return Err(format!(
                "requested display profile {}x{} is below safe minimum {}x{}",
                target.target_width,
                target.target_height,
                MIN_SAFE_DISPLAY_WIDTH,
                MIN_SAFE_DISPLAY_HEIGHT
            ));
        }

        #[cfg(target_os = "macos")]
        {
            Self::negotiate_macos(display_id, target)
        }
        #[cfg(target_os = "windows")]
        {
            Self::negotiate_windows(display_id, target)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (display_id, target);
            Err("display profile negotiation is only supported on macOS and Windows".to_owned())
        }
    }

    #[cfg(target_os = "macos")]
    fn negotiate_macos(display_id: u32, target: DisplayProfileTarget) -> Result<Self, String> {
        let mut map = active_overrides()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (resolved_id, current, modes) =
            crate::mac::workspace::query_display_modes_and_current(display_id)?;
        let baseline_original = map
            .get(&resolved_id)
            .map_or(current, |entry| entry.original_info);

        let Some(selected) = select_best_display_mode(&modes, current, target) else {
            return Ok(Self {
                change: DisplayProfileChange {
                    display_id: resolved_id,
                    original: baseline_original,
                    applied: current,
                    changed: false,
                },
                owns_override: false,
            });
        };

        if selected.same_geometry(&current) {
            return Ok(Self {
                change: DisplayProfileChange {
                    display_id: resolved_id,
                    original: baseline_original,
                    applied: current,
                    changed: false,
                },
                owns_override: false,
            });
        }

        let saved_original = crate::mac::workspace::apply_display_mode(resolved_id, selected.mode_index)?;
        if let Some(entry) = map.get_mut(&resolved_id) {
            // Preserve the true pre-session original mode; release the intermediate snapshot.
            drop(saved_original);
            entry.ref_count = entry.ref_count.saturating_add(1);
        } else {
            map.insert(
                resolved_id,
                ActiveOverrideEntry {
                    original_info: current,
                    saved: SavedOriginalMode::Mac(saved_original),
                    ref_count: 1,
                },
            );
        }

        Ok(Self {
            change: DisplayProfileChange {
                display_id: resolved_id,
                original: baseline_original,
                applied: selected,
                changed: true,
            },
            owns_override: true,
        })
    }

    #[cfg(target_os = "windows")]
    fn negotiate_windows(display_id: u32, target: DisplayProfileTarget) -> Result<Self, String> {
        let mut map = active_overrides()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (resolved_id, current, modes) =
            crate::win::workspace::query_display_modes_and_current(display_id)?;
        let baseline_original = map
            .get(&resolved_id)
            .map_or(current, |entry| entry.original_info);

        let Some(selected) = select_best_display_mode(&modes, current, target) else {
            return Ok(Self {
                change: DisplayProfileChange {
                    display_id: resolved_id,
                    original: baseline_original,
                    applied: current,
                    changed: false,
                },
                owns_override: false,
            });
        };

        if selected.same_geometry(&current) {
            return Ok(Self {
                change: DisplayProfileChange {
                    display_id: resolved_id,
                    original: baseline_original,
                    applied: current,
                    changed: false,
                },
                owns_override: false,
            });
        }

        let saved_original =
            crate::win::workspace::apply_display_mode(resolved_id, selected.mode_index)?;
        if let Some(entry) = map.get_mut(&resolved_id) {
            drop(saved_original);
            entry.ref_count = entry.ref_count.saturating_add(1);
        } else {
            map.insert(
                resolved_id,
                ActiveOverrideEntry {
                    original_info: current,
                    saved: SavedOriginalMode::Win(Box::new(saved_original)),
                    ref_count: 1,
                },
            );
        }

        Ok(Self {
            change: DisplayProfileChange {
                display_id: resolved_id,
                original: baseline_original,
                applied: selected,
                changed: true,
            },
            owns_override: true,
        })
    }

    /// Returns metadata describing the display's original and applied profile.
    pub const fn change(&self) -> DisplayProfileChange {
        self.change
    }

    /// Returns `true` if this guard currently holds an active OS mode override.
    pub const fn is_active(&self) -> bool {
        self.owns_override
    }

    /// Explicitly restores this guard's display profile (consuming the guard).
    pub fn restore(mut self) -> Result<(), String> {
        self.restore_inner()
    }

    fn restore_inner(&mut self) -> Result<(), String> {
        if !self.owns_override {
            return Ok(());
        }
        self.owns_override = false;

        let saved = {
            let mut map = active_overrides()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let remove_now = match map.get_mut(&self.change.display_id) {
                Some(entry) if entry.ref_count > 1 => {
                    entry.ref_count -= 1;
                    false
                }
                Some(_) => true,
                None => false,
            };
            if remove_now {
                map.remove(&self.change.display_id).map(|e| e.saved)
            } else {
                None
            }
        };

        if let Some(saved_mode) = saved {
            saved_mode.restore()?;
        }
        Ok(())
    }
}

impl Drop for DisplayProfileGuard {
    fn drop(&mut self) {
        let _ = self.restore_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    fn mode(w: u32, h: u32, scale: f32, hz: f64, idx: usize) -> DisplayModeInfo {
        DisplayModeInfo {
            logical_width: w,
            logical_height: h,
            pixel_width: ((w as f32) * scale).round() as u32,
            pixel_height: ((h as f32) * scale).round() as u32,
            scale_factor: scale,
            refresh_hz: hz,
            usable_for_desktop: true,
            mode_index: idx,
        }
    }

    #[test]
    fn select_best_display_mode_prefers_hidpi_aspect_and_refresh_safe_mode() {
        let current = mode(1728, 1117, 2.0, 120.0, 0);
        let modes = vec![
            current,
            mode(1440, 900, 1.0, 60.0, 1),
            mode(1440, 900, 2.0, 60.0, 2),
            mode(1440, 900, 2.0, 24.0, 3),
            mode(1280, 800, 2.0, 60.0, 4),
            mode(320, 200, 1.0, 60.0, 5), // sub-VGA rejected
        ];

        let target = DisplayProfileTarget::new(1440, 900, 2.0);
        let picked = select_best_display_mode(&modes, current, target)
            .expect("should select matching 1440x900@2x 60Hz HiDPI mode");
        assert_eq!(picked.mode_index, 2);
        assert_eq!((picked.logical_width, picked.logical_height), (1440, 900));
        assert!((picked.scale_factor - 2.0).abs() < 0.01);
        assert!(picked.refresh_hz >= 50.0);
    }

    #[test]
    fn select_best_display_mode_rejects_out_of_tolerance_targets() {
        let current = mode(1920, 1080, 1.0, 60.0, 0);
        let modes = vec![current, mode(2560, 1440, 1.0, 60.0, 1)];

        // Portrait phone aspect (9:19.5) must not force a distorted landscape mode.
        let portrait = DisplayProfileTarget::new(1080, 2340, 2.0);
        assert!(select_best_display_mode(&modes, current, portrait).is_none());

        // Sub-VGA target is always rejected.
        let tiny = DisplayProfileTarget::new(320, 240, 1.0);
        assert!(select_best_display_mode(&modes, current, tiny).is_none());
    }

    #[test]
    fn guard_restores_on_drop_panic_and_explicit_restore() {
        let display_id = 0x7FFF_1234;
        let restored = Arc::new(AtomicBool::new(false));
        let orig = mode(1920, 1080, 1.0, 60.0, 0);
        let applied = mode(1280, 720, 1.0, 60.0, 1);

        {
            let mut map = active_overrides().lock().unwrap();
            map.insert(
                display_id,
                ActiveOverrideEntry {
                    original_info: orig,
                    saved: SavedOriginalMode::Mock {
                        restored: Arc::clone(&restored),
                    },
                    ref_count: 1,
                },
            );
        }
        let guard = DisplayProfileGuard {
            change: DisplayProfileChange {
                display_id,
                original: orig,
                applied,
                changed: true,
            },
            owns_override: true,
        };
        assert!(guard.is_active());
        drop(guard);
        assert!(
            restored.load(Ordering::Acquire),
            "dropping DisplayProfileGuard must restore original mode"
        );

        // Also test unwind safety on panic.
        let restored_panic = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&restored_panic);
        let res = std::panic::catch_unwind(move || {
            {
                let mut map = active_overrides().lock().unwrap();
                map.insert(
                    display_id + 1,
                    ActiveOverrideEntry {
                        original_info: orig,
                        saved: SavedOriginalMode::Mock { restored: flag },
                        ref_count: 1,
                    },
                );
            }
            let _guard = DisplayProfileGuard {
                change: DisplayProfileChange {
                    display_id: display_id + 1,
                    original: orig,
                    applied,
                    changed: true,
                },
                owns_override: true,
            };
            panic!("simulated disconnect panic");
        });
        assert!(res.is_err());
        assert!(
            restored_panic.load(Ordering::Acquire),
            "panic unwinding must still restore original display mode"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_list_display_modes_enumerates_valid_primary_modes() {
        let modes = list_display_modes(0).expect("macOS primary display modes should enumerate");
        assert!(!modes.is_empty(), "primary display must expose >= 1 usable mode");
        assert!(modes.iter().all(|m| m.logical_width >= MIN_SAFE_DISPLAY_WIDTH
            && m.logical_height >= MIN_SAFE_DISPLAY_HEIGHT
            && m.usable_for_desktop));
    }
}
