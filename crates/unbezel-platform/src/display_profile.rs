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
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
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

/// Resolves a 0-based display index against Windows attached displays in a stable deterministic
/// order: primary display at index `0`, followed by remaining attached displays at `1, 2, ...`.
///
/// Guarantees `list_display_modes(id)`, `negotiate_display_profile(id, ...)`, and subsequent
/// `apply_display_mode(resolved_id, ...)` always address the exact same monitor.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn resolve_ordered_win_display<T>(
    attached: &[(bool, T)],
    display_id: u32,
) -> Result<(u32, &T), String> {
    if attached.is_empty() {
        return Err("no attached Windows display devices found".to_owned());
    }
    let mut ordered: Vec<&T> = Vec::with_capacity(attached.len());
    for (is_primary, item) in attached {
        if *is_primary {
            ordered.push(item);
        }
    }
    for (is_primary, item) in attached {
        if !*is_primary {
            ordered.push(item);
        }
    }
    ordered
        .get(display_id as usize)
        .copied()
        .map(|item| (display_id, item))
        .ok_or_else(|| {
            format!(
                "Windows display_id {display_id} out of range (attached displays: {})",
                ordered.len()
            )
        })
}

/// Resolves a macOS display selector against the active CoreGraphics display list.
///
/// Orders active displays with `main_id` at index `0` and all remaining active displays at
/// `1..N` in CoreGraphics order:
/// - `display_id == 0` always resolves to `main_id` (index `0`).
/// - Small 0-based indices `1..N` resolve to `ordered[display_id]`.
/// - Any `display_id` directly matching an active `CGDirectDisplayID` resolves to that display.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) fn resolve_ordered_mac_display(
    main_id: u32,
    active: &[u32],
    display_id: u32,
) -> Result<u32, String> {
    let mut ordered: Vec<u32> = Vec::with_capacity(active.len().saturating_add(1));
    if main_id != 0 {
        ordered.push(main_id);
    }
    for &id in active {
        if id != 0 && !ordered.contains(&id) {
            ordered.push(id);
        }
    }
    if ordered.is_empty() {
        return Err("no active macOS displays found".to_owned());
    }
    if display_id == 0 {
        return Ok(ordered[0]);
    }
    if let Some(&by_index) = ordered.get(display_id as usize) {
        return Ok(by_index);
    }
    if ordered.contains(&display_id) {
        return Ok(display_id);
    }
    Err(format!(
        "macOS display {display_id} not found (active displays: {})",
        ordered.len()
    ))
}

#[derive(Debug)]
enum SavedOriginalMode {
    #[cfg(target_os = "macos")]
    Mac(crate::mac::workspace::MacSavedDisplayMode),
    #[cfg(target_os = "windows")]
    Win(Box<crate::win::workspace::WinSavedDisplayMode>),
    #[cfg(test)]
    Mock {
        restored: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        fail_next: std::sync::Arc<std::sync::atomic::AtomicBool>,
        assert_unlocked: bool,
    },
}

impl SavedOriginalMode {
    fn restore(&self) -> Result<(), String> {
        #[cfg(not(any(target_os = "macos", target_os = "windows", test)))]
        {
            match *self {}
        }
        #[cfg(any(target_os = "macos", target_os = "windows", test))]
        match self {
            #[cfg(target_os = "macos")]
            Self::Mac(saved) => saved.restore(),
            #[cfg(target_os = "windows")]
            Self::Win(saved) => saved.restore(),
            #[cfg(test)]
            Self::Mock {
                restored,
                fail_next,
                assert_unlocked,
            } => {
                if *assert_unlocked {
                    assert!(
                        active_overrides().try_lock().is_ok(),
                        "active_overrides() mutex must not be held during blocking OS restore"
                    );
                }
                if fail_next.swap(false, Ordering::AcqRel) {
                    return Err("simulated OS display restore failure".to_owned());
                }
                restored.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
        }
    }
}

#[derive(Debug)]
struct ActiveOverrideEntry {
    generation: u64,
    original_info: DisplayModeInfo,
    saved: Option<SavedOriginalMode>,
    ref_count: usize,
    restoring: bool,
}

static ACTIVE_OVERRIDES: OnceLock<Mutex<HashMap<u32, ActiveOverrideEntry>>> = OnceLock::new();
static OVERRIDE_GENERATION: AtomicU64 = AtomicU64::new(1);

fn active_overrides() -> &'static Mutex<HashMap<u32, ActiveOverrideEntry>> {
    ACTIVE_OVERRIDES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_override_generation() -> u64 {
    OVERRIDE_GENERATION.fetch_add(1, Ordering::AcqRel)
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
/// are never restored twice. If an OS restore syscall fails, that display's saved original mode
/// remains tracked so a subsequent retry can still restore it.
pub fn restore_display_profile() -> Result<(), String> {
    // Snapshot and detach `SavedOriginalMode` without removing the map entry or holding the lock
    // across blocking OS restore syscalls.
    let pending: Vec<(u32, u64, SavedOriginalMode)> = {
        let mut map = active_overrides()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        for (&display_id, entry) in map.iter_mut() {
            if !entry.restoring
                && let Some(saved) = entry.saved.take()
            {
                entry.restoring = true;
                out.push((display_id, entry.generation, saved));
            }
        }
        out
    };

    let mut first_err: Option<String> = None;
    for (display_id, generation, saved) in pending {
        match saved.restore() {
            Ok(()) => {
                {
                    let mut map = active_overrides()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if map
                        .get(&display_id)
                        .is_some_and(|entry| entry.generation == generation)
                    {
                        map.remove(&display_id);
                    }
                }
            }
            Err(err) => {
                let mut map = active_overrides()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = map.get_mut(&display_id)
                    && entry.generation == generation
                {
                    entry.saved = Some(saved);
                    entry.restoring = false;
                    entry.ref_count = 0;
                }
                if first_err.is_none() {
                    first_err = Some(format!("restore display {display_id} failed: {err}"));
                }
            }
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
    generation: u64,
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
            Self::negotiate_with_ops(
                display_id,
                target,
                crate::mac::workspace::query_display_modes_and_current,
                |cg_id, mode_idx| {
                    crate::mac::workspace::apply_display_mode_for_cg_id(cg_id, mode_idx)
                        .map(SavedOriginalMode::Mac)
                },
            )
        }
        #[cfg(target_os = "windows")]
        {
            Self::negotiate_with_ops(
                display_id,
                target,
                crate::win::workspace::query_display_modes_and_current,
                |resolved_id, mode_idx| {
                    crate::win::workspace::apply_display_mode(resolved_id, mode_idx)
                        .map(|saved| SavedOriginalMode::Win(Box::new(saved)))
                },
            )
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (display_id, target);
            Err("display profile negotiation is only supported on macOS and Windows".to_owned())
        }
    }

    #[cfg_attr(not(any(target_os = "macos", target_os = "windows", test)), allow(dead_code))]
    fn negotiate_with_ops<Q, A>(
        display_id: u32,
        target: DisplayProfileTarget,
        query_modes: Q,
        apply_mode: A,
    ) -> Result<Self, String>
    where
        Q: FnOnce(u32) -> Result<(u32, DisplayModeInfo, Vec<DisplayModeInfo>), String>,
        A: FnOnce(u32, usize) -> Result<SavedOriginalMode, String>,
    {
        // Query OS modes WITHOUT holding `active_overrides()`.
        let (resolved_id, current, modes) = query_modes(display_id)?;

        let selected = select_best_display_mode(&modes, current, target);
        {
            let mut map = active_overrides()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let active_entry = map
                .get_mut(&resolved_id)
                .filter(|entry| !entry.restoring && entry.saved.is_some());

            match selected {
                None => {
                    let baseline_original = active_entry.map_or(current, |e| e.original_info);
                    return Ok(Self {
                        change: DisplayProfileChange {
                            display_id: resolved_id,
                            original: baseline_original,
                            applied: current,
                            changed: false,
                        },
                        owns_override: false,
                        generation: 0,
                    });
                }
                Some(sel) if sel.same_geometry(&current) => {
                    if let Some(entry) = active_entry {
                        // Repeat negotiate targeting the already-adapted mode: retain ownership so
                        // replacing the previous guard never drops ref_count to 0 and reverts the
                        // display while acknowledging `applied: true`.
                        entry.ref_count = entry.ref_count.saturating_add(1);
                        return Ok(Self {
                            change: DisplayProfileChange {
                                display_id: resolved_id,
                                original: entry.original_info,
                                applied: current,
                                changed: false,
                            },
                            owns_override: true,
                            generation: entry.generation,
                        });
                    }
                    return Ok(Self {
                        change: DisplayProfileChange {
                            display_id: resolved_id,
                            original: current,
                            applied: current,
                            changed: false,
                        },
                        owns_override: false,
                        generation: 0,
                    });
                }
                Some(_) => {}
            }
        }

        let selected = selected.expect("handled None above");
        // Perform the blocking OS display mode switch WITHOUT holding `active_overrides()`.
        let saved_original = apply_mode(resolved_id, selected.mode_index)?;

        let _discarded_saved: Option<SavedOriginalMode>;
        let (baseline_original, generation) = {
            let mut map = active_overrides()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = map
                .get_mut(&resolved_id)
                .filter(|entry| !entry.restoring && entry.saved.is_some())
            {
                // Preserve the true pre-session original mode; release the intermediate snapshot
                // after dropping the mutex.
                entry.ref_count = entry.ref_count.saturating_add(1);
                _discarded_saved = Some(saved_original);
                (entry.original_info, entry.generation)
            } else {
                let generation = next_override_generation();
                map.insert(
                    resolved_id,
                    ActiveOverrideEntry {
                        generation,
                        original_info: current,
                        saved: Some(saved_original),
                        ref_count: 1,
                        restoring: false,
                    },
                );
                _discarded_saved = None;
                (current, generation)
            }
        };

        Ok(Self {
            change: DisplayProfileChange {
                display_id: resolved_id,
                original: baseline_original,
                applied: selected,
                changed: true,
            },
            owns_override: true,
            generation,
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

        let to_restore = {
            let mut map = active_overrides()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match map.get_mut(&self.change.display_id) {
                // Stale guard from an earlier generation already restored by
                // `restore_display_profile()`: never touch the newer generation's override.
                Some(entry) if entry.generation != self.generation => None,
                Some(entry) if entry.ref_count > 1 => {
                    entry.ref_count -= 1;
                    None
                }
                Some(entry) if !entry.restoring => {
                    entry.saved.take().inspect(|_| {
                        entry.restoring = true;
                    })
                }
                _ => None,
            }
        };

        if let Some(saved_mode) = to_restore {
            match saved_mode.restore() {
                Ok(()) => {
                    {
                        let mut map = active_overrides()
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if map
                            .get(&self.change.display_id)
                            .is_some_and(|entry| entry.generation == self.generation)
                        {
                            map.remove(&self.change.display_id);
                        }
                    }
                }
                Err(err) => {
                    let mut map = active_overrides()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(entry) = map.get_mut(&self.change.display_id)
                        && entry.generation == self.generation
                    {
                        entry.saved = Some(saved_mode);
                        entry.restoring = false;
                        // Mark ref_count = 0 so the orphaned override remains recoverable via
                        // `restore_display_profile()` and cleanly adoptable by a subsequent
                        // `negotiate()` without leaking a phantom reference count.
                        entry.ref_count = 0;
                    }
                    return Err(err);
                }
            }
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
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    fn test_override_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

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
    fn win_multi_monitor_index_puts_primary_at_zero_and_is_consistent() {
        // Primary display is NOT first in `EnumDisplayDevicesW` output.
        let attached = vec![
            (false, "DISPLAY1"),
            (true, "DISPLAY2"),
            (false, "DISPLAY3"),
        ];
        assert_eq!(resolve_ordered_win_display(&attached, 0), Ok((0, &"DISPLAY2")));
        assert_eq!(resolve_ordered_win_display(&attached, 1), Ok((1, &"DISPLAY1")));
        assert_eq!(resolve_ordered_win_display(&attached, 2), Ok((2, &"DISPLAY3")));
        assert!(resolve_ordered_win_display(&attached, 3).is_err());
        assert!(resolve_ordered_win_display::<&str>(&[], 0).is_err());

        // Round-trip: passing the returned resolved_id resolves to the exact same monitor.
        for id in 0..3 {
            let (resolved, dev) = resolve_ordered_win_display(&attached, id).unwrap();
            let (resolved2, dev2) = resolve_ordered_win_display(&attached, resolved).unwrap();
            assert_eq!((resolved, dev), (resolved2, dev2));
        }
    }

    #[test]
    fn mac_multi_monitor_index_resolves_zero_based_and_raw_cg_ids() {
        let active = [2_077_751_298_u32, 69_733_382, 999_111_222];
        let main_id = 69_733_382_u32;

        // 0 = primary, 1..N = secondary displays in CoreGraphics order.
        assert_eq!(resolve_ordered_mac_display(main_id, &active, 0), Ok(69_733_382));
        assert_eq!(
            resolve_ordered_mac_display(main_id, &active, 1),
            Ok(2_077_751_298)
        );
        assert_eq!(
            resolve_ordered_mac_display(main_id, &active, 2),
            Ok(999_111_222)
        );
        assert!(resolve_ordered_mac_display(main_id, &active, 3).is_err());

        // Raw CGDirectDisplayIDs still resolve directly to the matching online display.
        assert_eq!(
            resolve_ordered_mac_display(main_id, &active, 69_733_382),
            Ok(69_733_382)
        );
        assert_eq!(
            resolve_ordered_mac_display(main_id, &active, 2_077_751_298),
            Ok(2_077_751_298)
        );
        assert_eq!(
            resolve_ordered_mac_display(main_id, &active, 999_111_222),
            Ok(999_111_222)
        );
        assert!(resolve_ordered_mac_display(main_id, &active, 12_345_678).is_err());

        // Small real CGDirectDisplayIDs (e.g. main=1, secondary=2 on Apple Silicon):
        // index 0 -> main (1), index 1 -> secondary (2), raw 2 -> secondary (2).
        assert_eq!(resolve_ordered_mac_display(1, &[1, 2], 0), Ok(1));
        assert_eq!(resolve_ordered_mac_display(1, &[1, 2], 1), Ok(2));
        assert_eq!(resolve_ordered_mac_display(1, &[1, 2], 2), Ok(2));
        // Single display with raw ID 1 accepts both 0 and 1.
        assert_eq!(resolve_ordered_mac_display(1, &[1], 0), Ok(1));
        assert_eq!(resolve_ordered_mac_display(1, &[1], 1), Ok(1));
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
        let _serial = test_override_lock();
        let display_id = 0x7FFF_1234;
        let restored = Arc::new(AtomicUsize::new(0));
        let orig = mode(1920, 1080, 1.0, 60.0, 0);
        let applied = mode(1280, 720, 1.0, 60.0, 1);
        let generation = next_override_generation();

        {
            let mut map = active_overrides().lock().unwrap();
            map.insert(
                display_id,
                ActiveOverrideEntry {
                    generation,
                    original_info: orig,
                    saved: Some(SavedOriginalMode::Mock {
                        restored: Arc::clone(&restored),
                        fail_next: Arc::new(AtomicBool::new(false)),
                        assert_unlocked: true,
                    }),
                    ref_count: 1,
                    restoring: false,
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
            generation,
        };
        assert!(guard.is_active());
        drop(guard);
        assert_eq!(
            restored.load(Ordering::Acquire),
            1,
            "dropping DisplayProfileGuard must restore original mode exactly once"
        );

        // Also test unwind safety on panic.
        let restored_panic = Arc::new(AtomicUsize::new(0));
        let flag = Arc::clone(&restored_panic);
        let gen_panic = next_override_generation();
        let res = std::panic::catch_unwind(move || {
            {
                let mut map = active_overrides().lock().unwrap();
                map.insert(
                    display_id + 1,
                    ActiveOverrideEntry {
                        generation: gen_panic,
                        original_info: orig,
                        saved: Some(SavedOriginalMode::Mock {
                            restored: flag,
                            fail_next: Arc::new(AtomicBool::new(false)),
                            assert_unlocked: true,
                        }),
                        ref_count: 1,
                        restoring: false,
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
                generation: gen_panic,
            };
            panic!("simulated disconnect panic");
        });
        assert!(res.is_err());
        assert_eq!(
            restored_panic.load(Ordering::Acquire),
            1,
            "panic unwinding must still restore original display mode"
        );
    }

    #[test]
    fn repeat_negotiate_to_already_adapted_mode_retains_override_across_guard_replacement() {
        let _serial = test_override_lock();
        let display_id = 0x7FFF_2001;
        let orig = mode(2560, 1440, 1.0, 60.0, 0);
        let adapted = mode(1920, 1080, 1.0, 60.0, 1);
        let modes = vec![orig, adapted];
        let restored = Arc::new(AtomicUsize::new(0));
        let apply_calls = Arc::new(AtomicUsize::new(0));

        // 1. Initial negotiation adapts display 2560x1440 -> 1920x1080.
        let g1 = DisplayProfileGuard::negotiate_with_ops(
            display_id,
            DisplayProfileTarget::new(1920, 1080, 1.0),
            |id| {
                assert!(active_overrides().try_lock().is_ok());
                Ok((id, orig, modes.clone()))
            },
            |_id, mode_idx| {
                assert!(
                    active_overrides().try_lock().is_ok(),
                    "active_overrides() must not be locked during OS apply_mode"
                );
                assert_eq!(mode_idx, adapted.mode_index);
                apply_calls.fetch_add(1, Ordering::AcqRel);
                Ok(SavedOriginalMode::Mock {
                    restored: Arc::clone(&restored),
                    fail_next: Arc::new(AtomicBool::new(false)),
                    assert_unlocked: true,
                })
            },
        )
        .unwrap();
        assert!(g1.is_active());
        assert!(g1.change().changed);
        assert_eq!(apply_calls.load(Ordering::Acquire), 1);

        // 2. Repeat negotiate targeting the ALREADY-adapted 1920x1080 mode must NOT call OS
        // apply_mode again, MUST increment ref_count, and MUST return owns_override = true.
        let g2 = DisplayProfileGuard::negotiate_with_ops(
            display_id,
            DisplayProfileTarget::new(1920, 1080, 1.0),
            |id| Ok((id, adapted, modes.clone())),
            |_id, _idx| panic!("repeat negotiate to matching mode must not re-apply OS mode"),
        )
        .unwrap();
        assert!(g2.is_active());
        assert!(!g2.change().changed);
        assert_eq!(g2.change().original, orig);
        assert_eq!(g2.change().applied, adapted);
        assert_eq!(g2.generation, g1.generation);

        // 3. Simulates `hub/workspace.rs` replacing `g1` with `g2` in `HashMap::insert`:
        // dropping `g1` MUST decrement ref_count 2->1 and MUST NOT restore the display!
        drop(g1);
        assert_eq!(
            restored.load(Ordering::Acquire),
            0,
            "dropping replaced guard after repeat negotiate must keep adapted mode active"
        );

        // 4. Dropping the final guard `g2` restores the true original mode exactly once.
        drop(g2);
        assert_eq!(restored.load(Ordering::Acquire), 1);
    }

    #[test]
    fn failed_restore_keeps_saved_mode_and_stale_guard_respects_generation() {
        let _serial = test_override_lock();
        let display_id = 0x7FFF_2002;
        let orig = mode(2560, 1440, 1.0, 60.0, 0);
        let adapted = mode(1920, 1080, 1.0, 60.0, 1);
        let modes = vec![orig, adapted];
        let restored = Arc::new(AtomicUsize::new(0));
        let fail_next = Arc::new(AtomicBool::new(true));

        let g1 = DisplayProfileGuard::negotiate_with_ops(
            display_id,
            DisplayProfileTarget::new(1920, 1080, 1.0),
            |id| Ok((id, orig, modes.clone())),
            |_id, _idx| {
                Ok(SavedOriginalMode::Mock {
                    restored: Arc::clone(&restored),
                    fail_next: Arc::clone(&fail_next),
                    assert_unlocked: true,
                })
            },
        )
        .unwrap();

        // First restore fails transiently -> SavedOriginalMode MUST remain in active_overrides!
        let err = g1.restore();
        assert!(err.is_err());
        assert_eq!(restored.load(Ordering::Acquire), 0);
        assert!(
            active_overrides()
                .lock()
                .unwrap()
                .contains_key(&display_id),
            "failed restore must retain SavedOriginalMode for retry"
        );

        // Retry via restore_display_profile() succeeds and cleans up the entry.
        restore_display_profile().unwrap();
        assert_eq!(restored.load(Ordering::Acquire), 1);
        assert!(
            !active_overrides()
                .lock()
                .unwrap()
                .contains_key(&display_id)
        );

        // Generation isolation: g_old restored via restore_display_profile(), then g_new takes
        // over same display_id; dropping g_old must NEVER disturb g_new!
        let restored_old = Arc::new(AtomicUsize::new(0));
        let restored_new = Arc::new(AtomicUsize::new(0));
        let g_old = DisplayProfileGuard::negotiate_with_ops(
            display_id,
            DisplayProfileTarget::new(1920, 1080, 1.0),
            |id| Ok((id, orig, modes.clone())),
            |_id, _idx| {
                Ok(SavedOriginalMode::Mock {
                    restored: Arc::clone(&restored_old),
                    fail_next: Arc::new(AtomicBool::new(false)),
                    assert_unlocked: true,
                })
            },
        )
        .unwrap();
        restore_display_profile().unwrap();
        assert_eq!(restored_old.load(Ordering::Acquire), 1);

        let g_new = DisplayProfileGuard::negotiate_with_ops(
            display_id,
            DisplayProfileTarget::new(1920, 1080, 1.0),
            |id| Ok((id, orig, modes.clone())),
            |_id, _idx| {
                Ok(SavedOriginalMode::Mock {
                    restored: Arc::clone(&restored_new),
                    fail_next: Arc::new(AtomicBool::new(false)),
                    assert_unlocked: true,
                })
            },
        )
        .unwrap();
        assert_ne!(g_old.generation, g_new.generation);

        drop(g_old);
        assert_eq!(
            restored_new.load(Ordering::Acquire),
            0,
            "dropping stale guard from older generation must never restore newer override"
        );
        drop(g_new);
        assert_eq!(restored_new.load(Ordering::Acquire), 1);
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
