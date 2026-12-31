//! macOS foreground application & fullscreen state poller (`CoreFoundation` / `ApplicationServices` / `CoreGraphics`).
//!
//! Emits [`crate::traits::PlatformEvent::ForegroundApp`] whenever the focused application name or
//! fullscreen state changes so `unbezel-core`'s `lock_on_fullscreen` edge resistance locks screen
//! edges during macOS fullscreen video playback and fullscreen apps (matching `win.rs`'s poller).
//!
//! Safety invariants:
//! - Uses pure C `CoreFoundation`, `ApplicationServices` (`AXUIElement`), and `CoreGraphics` APIs
//!   (zero `AppKit` main-thread requirement, zero `objc_msgSend`).
//! - Wraps every owned `CFTypeRef` in RAII [`OwnedCf`].
//! - Sets bounded `AXUIElementSetMessagingTimeout` strictly on per-app / per-window AX objects
//!   (never mutating the process-wide system AX timeout).
//! - Drains an `AutoreleasePool` and catches panics on every poll iteration.
//! - Excludes Unbezel's own process PID so Unbezel's full-display `SlideViewport` / Privacy Curtain
//!   never self-locks edges.

use std::{
    ffi::{CStr, CString, c_char, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

use super::{AutoreleasePool, CGPoint, CGRect, CGSize, MacHookGlobals};
use crate::traits::PlatformEvent;

type CFTypeRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFNumberRef = *const c_void;
type AXUIElementRef = *const c_void;
type AXValueRef = *const c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT32_TYPE: isize = 3;
const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;

const K_AX_ERROR_SUCCESS: i32 = 0;
const K_AX_ERROR_ATTRIBUTE_UNSUPPORTED: i32 = -25205;
const K_AX_ERROR_NO_VALUE: i32 = -25212;

const K_AX_VALUE_TYPE_CG_POINT: u32 = 1;
const K_AX_VALUE_TYPE_CG_SIZE: u32 = 2;

const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

const FOREGROUND_POLL_INTERVAL: Duration = Duration::from_millis(200);
const AX_MESSAGING_TIMEOUT_SECS: f32 = 0.35;
const FULLSCREEN_BOUNDS_TOLERANCE_PT: f64 = 2.0;
const AX_CG_BOUNDS_MATCH_TOLERANCE_PT: f64 = 6.0;
const MIN_FOREGROUND_WINDOW_W: f64 = 320.0;
const MIN_FOREGROUND_WINDOW_H: f64 = 240.0;
const MAX_AX_WINDOWS_SCAN: isize = 16;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: CFTypeRef);
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: CFTypeRef) -> u8;
    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetLength(the_string: CFStringRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> *const c_void;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(number: CFNumberRef, the_type: isize, value_ptr: *mut c_void) -> u8;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetValue(value: AXValueRef, the_type: u32, value_ptr: *mut c_void) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    static kCGWindowOwnerPID: CFStringRef;
    static kCGWindowOwnerName: CFStringRef;
    static kCGWindowLayer: CFStringRef;
    static kCGWindowAlpha: CFStringRef;
    static kCGWindowBounds: CFStringRef;

    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
    fn CGRectMakeWithDictionaryRepresentation(dict: CFDictionaryRef, rect: *mut CGRect) -> u8;
}

struct OwnedCf(CFTypeRef);

impl OwnedCf {
    fn new(raw: CFTypeRef) -> Option<Self> {
        (!raw.is_null()).then_some(Self(raw))
    }

    fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for OwnedCf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `OwnedCf` exclusively owns a retained `CFTypeRef` obtained via CoreFoundation
            // `Create`/`Copy` APIs.
            unsafe {
                CFRelease(self.0);
            }
            self.0 = ptr::null();
        }
    }
}

/// Outcome of reading a window's `AXFullScreen` attribute via `ApplicationServices`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AxFullScreenAttr {
    /// `AXFullScreen` returned `kCFBooleanTrue`.
    True,
    /// `AXFullScreen` returned `kCFBooleanFalse`.
    False,
    /// Window explicitly does not support `AXFullScreen` (`kAXErrorAttributeUnsupported` or
    /// `kAXErrorNoValue`).
    Unsupported,
    /// Query failed transiently, AX permission was unavailable, or no AX window matched this CG
    /// window.
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AxWindowProbe {
    pub(crate) bounds: Option<(f64, f64, f64, f64)>,
    pub(crate) ax_fullscreen: AxFullScreenAttr,
    /// `Some(true)` = confirmed close button present, `Some(false)` = confirmed unsupported/absent,
    /// `None` = query failed or unknown.
    pub(crate) has_close_button: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AxForegroundProbe {
    pub(crate) pid: Option<i32>,
    pub(crate) app_name: Option<String>,
    pub(crate) windows: Vec<AxWindowProbe>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CgWindowSample {
    pub(crate) owner_pid: i32,
    pub(crate) owner_name: String,
    pub(crate) layer: i32,
    pub(crate) alpha: f64,
    pub(crate) bounds: (f64, f64, f64, f64),
}

fn rect_is_finite(bounds: (f64, f64, f64, f64)) -> bool {
    let (x, y, w, h) = bounds;
    x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()
}

fn bounds_covers_any_display(
    window_bounds: (f64, f64, f64, f64),
    displays: &[(f64, f64, f64, f64)],
) -> bool {
    if !rect_is_finite(window_bounds) {
        return false;
    }
    let (wx, wy, ww, wh) = window_bounds;
    displays.iter().any(|&(dx, dy, dw, dh)| {
        dw >= MIN_FOREGROUND_WINDOW_W
            && dh >= MIN_FOREGROUND_WINDOW_H
            && ww >= dw - FULLSCREEN_BOUNDS_TOLERANCE_PT
            && wh >= dh - FULLSCREEN_BOUNDS_TOLERANCE_PT
            && (wx - dx).abs() <= FULLSCREEN_BOUNDS_TOLERANCE_PT
            && (wy - dy).abs() <= FULLSCREEN_BOUNDS_TOLERANCE_PT
    })
}

fn bounds_approximately_match(a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)) -> bool {
    rect_is_finite(a)
        && rect_is_finite(b)
        && (a.0 - b.0).abs() <= AX_CG_BOUNDS_MATCH_TOLERANCE_PT
        && (a.1 - b.1).abs() <= AX_CG_BOUNDS_MATCH_TOLERANCE_PT
        && (a.2 - b.2).abs() <= AX_CG_BOUNDS_MATCH_TOLERANCE_PT
        && (a.3 - b.3).abs() <= AX_CG_BOUNDS_MATCH_TOLERANCE_PT
}

/// Pure classifier deciding whether an on-screen macOS foreground window represents a genuine
/// fullscreen experience (native macOS Fullscreen Space, HTML5 `<video>` fullscreen, borderless
/// video player, presentation mode, or fullscreen game) versus a regular or zoomed desktop window.
pub(crate) fn classify_macos_window_fullscreen(
    window_bounds: (f64, f64, f64, f64),
    window_layer: i32,
    owner_name: &str,
    displays: &[(f64, f64, f64, f64)],
    ax_fullscreen: AxFullScreenAttr,
    has_close_button: Option<bool>,
) -> bool {
    if is_macos_desktop_shell(owner_name) {
        return false;
    }
    if ax_fullscreen == AxFullScreenAttr::True {
        return true;
    }
    if window_layer < 0 || !bounds_covers_any_display(window_bounds, displays) {
        return false;
    }
    // Elevated fullscreen overlays (presentations, shielding games, borderless players above the
    // normal desktop layer) are always fullscreen when they cover a display.
    if window_layer > 0 {
        return true;
    }
    // On `layer == 0`, any window exposing a close button without `AXFullScreen=true` is a titled
    // desktop window (e.g. maximized on a monitor with auto-hidden Menu Bar and Dock) — even when
    // `AXFullScreen` is unsupported or timed out.
    if has_close_button == Some(true) {
        return false;
    }
    // If `AXFullScreen` explicitly reported `false`, only accept the window as borderless
    // fullscreen when `AXCloseButton` is confirmed absent (`Some(false)`).
    if ax_fullscreen == AxFullScreenAttr::False && has_close_button != Some(false) {
        return false;
    }
    true
}

fn match_ax_window(
    ax: &AxForegroundProbe,
    cg_bounds: (f64, f64, f64, f64),
    same_pid_window_count: usize,
) -> Option<&AxWindowProbe> {
    if let Some(exact) = ax.windows.iter().find(|w| {
        w.bounds
            .is_some_and(|b| bounds_approximately_match(b, cg_bounds))
    }) {
        return Some(exact);
    }
    // Only fall back to a bounds-less AX probe when the foreground process has a single visible
    // window on screen; when a process owns multiple windows (e.g. a normal browser window plus a
    // separate borderless fullscreen video window), never cross-contaminate AX attributes.
    if same_pid_window_count == 1 {
        return ax.windows.iter().find(|w| w.bounds.is_none());
    }
    None
}

/// Pure foreground + fullscreen evaluator combining AX metadata with the front-to-back
/// `CoreGraphics` window snapshot.
pub(crate) fn evaluate_macos_foreground(
    self_pid: i32,
    ax: &AxForegroundProbe,
    cg_windows: &[CgWindowSample],
    displays: &[(f64, f64, f64, f64)],
) -> (Option<String>, bool) {
    if ax.pid == Some(self_pid) {
        return (ax.app_name.clone(), false);
    }
    let ax_non_shell = ax
        .app_name
        .as_deref()
        .is_none_or(|name| !is_macos_desktop_shell(name));
    if ax_non_shell
        && ax
            .windows
            .iter()
            .any(|w| w.ax_fullscreen == AxFullScreenAttr::True)
    {
        return (ax.app_name.clone(), true);
    }
    if displays.is_empty() {
        return (ax.app_name.clone(), false);
    }

    if let Some(active_pid) = ax.pid {
        return evaluate_known_pid_foreground(active_pid, ax, cg_windows, displays);
    }
    evaluate_fallback_cg_foreground(self_pid, ax.app_name.as_deref(), cg_windows, displays)
}

fn evaluate_known_pid_foreground(
    active_pid: i32,
    ax: &AxForegroundProbe,
    cg_windows: &[CgWindowSample],
    displays: &[(f64, f64, f64, f64)],
) -> (Option<String>, bool) {
    let mut app_name = ax.app_name.clone();
    let matching_count = cg_windows
        .iter()
        .filter(|w| {
            w.owner_pid == active_pid
                && w.alpha > 0.01
                && w.layer >= 0
                && !is_macos_desktop_shell(&w.owner_name)
                && rect_is_finite(w.bounds)
        })
        .count();

    for win in cg_windows {
        if win.owner_pid != active_pid
            || win.alpha <= 0.01
            || win.layer < 0
            || is_macos_desktop_shell(&win.owner_name)
            || !rect_is_finite(win.bounds)
        {
            continue;
        }
        if app_name.is_none() && !win.owner_name.is_empty() {
            app_name = Some(win.owner_name.clone());
        }
        let (ax_fs, has_close) = match match_ax_window(ax, win.bounds, matching_count) {
            Some(probe) => (probe.ax_fullscreen, probe.has_close_button),
            None => (AxFullScreenAttr::Unknown, None),
        };
        if classify_macos_window_fullscreen(
            win.bounds,
            win.layer,
            &win.owner_name,
            displays,
            ax_fs,
            has_close,
        ) {
            return (app_name, true);
        }
    }
    (app_name, false)
}

fn evaluate_fallback_cg_foreground(
    self_pid: i32,
    ax_app_name: Option<&str>,
    cg_windows: &[CgWindowSample],
    displays: &[(f64, f64, f64, f64)],
) -> (Option<String>, bool) {
    let mut fallback_any_name: Option<String> = ax_app_name.map(str::to_owned);
    let mut anchored_pid: Option<i32> = None;
    let mut anchored_name: Option<String> = ax_app_name.map(str::to_owned);

    for win in cg_windows {
        if win.owner_pid <= 0
            || win.owner_pid == self_pid
            || win.alpha <= 0.01
            || win.layer < 0
            || is_macos_desktop_shell(&win.owner_name)
            || !rect_is_finite(win.bounds)
        {
            continue;
        }
        if fallback_any_name.is_none() && !win.owner_name.is_empty() {
            fallback_any_name = Some(win.owner_name.clone());
        }

        // Elevated windows (`layer > 0`) only anchor/trigger fullscreen when they cover a display
        // (e.g. Keynote presentations or shielding games). Small floating HUDs (FPS counters,
        // status pills, PiP overlays) are skipped so they never shadow a fullscreen app beneath.
        if win.layer > 0 {
            if anchored_pid.is_none_or(|pid| pid == win.owner_pid)
                && bounds_covers_any_display(win.bounds, displays)
            {
                let name = if win.owner_name.is_empty() {
                    anchored_name.or(fallback_any_name)
                } else {
                    Some(win.owner_name.clone())
                };
                return (name, true);
            }
            continue;
        }

        // Skip tiny normal-layer popovers/tooltips when anchoring the frontmost application.
        if win.bounds.2 < MIN_FOREGROUND_WINDOW_W || win.bounds.3 < MIN_FOREGROUND_WINDOW_H {
            continue;
        }
        let active_pid = *anchored_pid.get_or_insert(win.owner_pid);
        if win.owner_pid != active_pid {
            continue;
        }
        if anchored_name.is_none() && !win.owner_name.is_empty() {
            anchored_name = Some(win.owner_name.clone());
        }
        if classify_macos_window_fullscreen(
            win.bounds,
            win.layer,
            &win.owner_name,
            displays,
            AxFullScreenAttr::Unknown,
            None,
        ) {
            return (anchored_name.or(fallback_any_name), true);
        }
    }

    (anchored_name.or(fallback_any_name), false)
}

fn is_macos_desktop_shell(owner_name: &str) -> bool {
    matches!(
        owner_name,
        "WindowServer"
            | "Dock"
            | "Wallpaper"
            | "Control Center"
            | "ControlCenter"
            | "SystemUIServer"
            | "Notification Center"
            | "NotificationCenter"
            | "Spotlight"
            | "loginwindow"
    )
}

fn cf_string_from_str(s: &str) -> Option<OwnedCf> {
    let cstr = CString::new(s).ok()?;
    // SAFETY: Valid NUL-terminated UTF-8 string passed to `CFStringCreateWithCString`.
    OwnedCf::new(unsafe {
        CFStringCreateWithCString(ptr::null(), cstr.as_ptr(), K_CF_STRING_ENCODING_UTF8)
    })
}

fn cf_string_to_rust(raw: CFTypeRef) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: Verifies `CFString` type ID before querying UTF-8 byte bounds and copying into a
    // freshly sized buffer.
    unsafe {
        if CFGetTypeID(raw) != CFStringGetTypeID() {
            return None;
        }
        let len = CFStringGetLength(raw);
        if len <= 0 {
            return Some(String::new());
        }
        let max_bytes = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8);
        if max_bytes <= 0 {
            return None;
        }
        let mut buf = vec![0u8; usize::try_from(max_bytes).ok()?.saturating_add(1)];
        let ok = CFStringGetCString(
            raw,
            buf.as_mut_ptr().cast::<c_char>(),
            isize::try_from(buf.len()).ok()?,
            K_CF_STRING_ENCODING_UTF8,
        );
        if ok == 0 {
            return None;
        }
        CStr::from_ptr(buf.as_ptr().cast::<c_char>())
            .to_str()
            .ok()
            .map(str::to_owned)
    }
}

fn cf_number_i32(raw: CFTypeRef) -> Option<i32> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: Verifies `CFNumber` type ID before reading a 32-bit signed integer.
    unsafe {
        if CFGetTypeID(raw) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: i32 = 0;
        let ok = CFNumberGetValue(raw, K_CF_NUMBER_SINT32_TYPE, (&raw mut out).cast());
        (ok != 0).then_some(out)
    }
}

fn cf_number_f64(raw: CFTypeRef) -> Option<f64> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: Verifies `CFNumber` type ID before reading an `f64`.
    unsafe {
        if CFGetTypeID(raw) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: f64 = 0.0;
        let ok = CFNumberGetValue(raw, K_CF_NUMBER_FLOAT64_TYPE, (&raw mut out).cast());
        (ok != 0).then_some(out)
    }
}

fn ax_copy_attr_raw(element: AXUIElementRef, attr: &str) -> (i32, Option<OwnedCf>) {
    let Some(key) = cf_string_from_str(attr) else {
        return (-1, None);
    };
    let mut val: CFTypeRef = ptr::null();
    // SAFETY: `element` and `key` are valid non-null CF objects; `val` receives a retained value
    // on `K_AX_ERROR_SUCCESS` which is immediately wrapped in `OwnedCf`.
    let rc = unsafe { AXUIElementCopyAttributeValue(element, key.as_ptr(), &raw mut val) };
    if rc != K_AX_ERROR_SUCCESS {
        return (rc, None);
    }
    (rc, OwnedCf::new(val))
}

fn ax_copy_attr(element: AXUIElementRef, attr: &str) -> Option<OwnedCf> {
    ax_copy_attr_raw(element, attr).1
}

fn ax_window_bounds(win: AXUIElementRef) -> Option<(f64, f64, f64, f64)> {
    let pos_cf = ax_copy_attr(win, "AXPosition")?;
    let size_cf = ax_copy_attr(win, "AXSize")?;
    // SAFETY: Verifies `AXValue` type ID before decoding `CGPoint` / `CGSize` structs.
    unsafe {
        let ax_val_type = AXValueGetTypeID();
        if CFGetTypeID(pos_cf.as_ptr()) != ax_val_type
            || CFGetTypeID(size_cf.as_ptr()) != ax_val_type
        {
            return None;
        }
        let mut pt = CGPoint { x: 0.0, y: 0.0 };
        let mut sz = CGSize {
            width: 0.0,
            height: 0.0,
        };
        if AXValueGetValue(
            pos_cf.as_ptr(),
            K_AX_VALUE_TYPE_CG_POINT,
            (&raw mut pt).cast(),
        ) == 0
            || AXValueGetValue(
                size_cf.as_ptr(),
                K_AX_VALUE_TYPE_CG_SIZE,
                (&raw mut sz).cast(),
            ) == 0
        {
            return None;
        }
        let bounds = (pt.x, pt.y, sz.width, sz.height);
        (rect_is_finite(bounds) && sz.width > 0.0 && sz.height > 0.0).then_some(bounds)
    }
}

fn probe_ax_window(win: AXUIElementRef) -> AxWindowProbe {
    // SAFETY: Sets timeout strictly on this individual window element (never process-wide).
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(win, AX_MESSAGING_TIMEOUT_SECS);
    }
    let bounds = ax_window_bounds(win);
    let ax_fullscreen = match ax_copy_attr_raw(win, "AXFullScreen") {
        (K_AX_ERROR_SUCCESS, Some(fs_cf)) => {
            // SAFETY: Verifies `CFBoolean` type ID before reading boolean value.
            unsafe {
                if CFGetTypeID(fs_cf.as_ptr()) == CFBooleanGetTypeID() {
                    if CFBooleanGetValue(fs_cf.as_ptr()) != 0 {
                        AxFullScreenAttr::True
                    } else {
                        AxFullScreenAttr::False
                    }
                } else {
                    AxFullScreenAttr::Unknown
                }
            }
        }
        (K_AX_ERROR_ATTRIBUTE_UNSUPPORTED | K_AX_ERROR_NO_VALUE, _) => {
            AxFullScreenAttr::Unsupported
        }
        _ => AxFullScreenAttr::Unknown,
    };
    let has_close_button = match ax_copy_attr_raw(win, "AXCloseButton") {
        (K_AX_ERROR_SUCCESS, Some(_)) => Some(true),
        (K_AX_ERROR_ATTRIBUTE_UNSUPPORTED | K_AX_ERROR_NO_VALUE, _) => Some(false),
        _ => None,
    };
    AxWindowProbe {
        bounds,
        ax_fullscreen,
        has_close_button,
    }
}

fn push_unique_ax_window(windows: &mut Vec<AxWindowProbe>, probe: AxWindowProbe) {
    if let Some(bounds) = probe.bounds
        && windows.iter().any(|existing| {
            existing
                .bounds
                .is_some_and(|b| bounds_approximately_match(b, bounds))
        })
    {
        return;
    }
    windows.push(probe);
}

fn probe_ax_foreground() -> (AxForegroundProbe, Option<OwnedCf>) {
    let mut out = AxForegroundProbe::default();
    // SAFETY: System-wide AX handle is thread-safe and released by `OwnedCf`. We intentionally do
    // NOT call `AXUIElementSetMessagingTimeout` on `sys` because Apple documents that setting a
    // timeout on the system-wide element mutates the global timeout for the entire process.
    let Some(sys) = OwnedCf::new(unsafe { AXUIElementCreateSystemWide() }) else {
        return (out, None);
    };
    let Some(focused_app) = ax_copy_attr(sys.as_ptr(), "AXFocusedApplication") else {
        return (out, None);
    };
    // SAFETY: Valid per-application AXUIElement handle; timeout applies only to this handle.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(focused_app.as_ptr(), AX_MESSAGING_TIMEOUT_SECS);
        let mut pid: i32 = 0;
        if AXUIElementGetPid(focused_app.as_ptr(), &raw mut pid) == K_AX_ERROR_SUCCESS && pid > 0 {
            out.pid = Some(pid);
        }
    }
    if let Some(title_cf) = ax_copy_attr(focused_app.as_ptr(), "AXTitle")
        && let Some(title) = cf_string_to_rust(title_cf.as_ptr())
        && !title.is_empty()
    {
        out.app_name = Some(title);
    }
    if out.pid == i32::try_from(std::process::id()).ok() {
        return (out, None);
    }
    if let Some(focused_win) = ax_copy_attr(focused_app.as_ptr(), "AXFocusedWindow") {
        push_unique_ax_window(&mut out.windows, probe_ax_window(focused_win.as_ptr()));
    }
    if let Some(main_win) = ax_copy_attr(focused_app.as_ptr(), "AXMainWindow") {
        push_unique_ax_window(&mut out.windows, probe_ax_window(main_win.as_ptr()));
    }
    (out, Some(focused_app))
}

/// Supplements `ax.windows` from `AXWindows` only when the foreground PID owns a full-display
/// `layer == 0` CG window that did not match `AXFocusedWindow`/`AXMainWindow` (e.g. multi-monitor
/// browser with a maximized second window or separate fullscreen video window).
fn probe_unmatched_full_display_ax_windows(
    focused_app: &OwnedCf,
    active_pid: i32,
    ax: &mut AxForegroundProbe,
    cg_windows: &[CgWindowSample],
    displays: &[(f64, f64, f64, f64)],
) {
    let unmatched_targets: Vec<(f64, f64, f64, f64)> = cg_windows
        .iter()
        .filter(|w| {
            w.owner_pid == active_pid
                && w.alpha > 0.01
                && w.layer == 0
                && !is_macos_desktop_shell(&w.owner_name)
                && bounds_covers_any_display(w.bounds, displays)
                && !ax.windows.iter().any(|p| {
                    p.bounds
                        .is_some_and(|b| bounds_approximately_match(b, w.bounds))
                })
        })
        .map(|w| w.bounds)
        .collect();
    if unmatched_targets.is_empty() {
        return;
    }
    let Some(ax_wins) = ax_copy_attr(focused_app.as_ptr(), "AXWindows") else {
        return;
    };
    // SAFETY: Verifies `CFArray` type ID and bounds before inspecting elements.
    unsafe {
        if CFGetTypeID(ax_wins.as_ptr()) != CFArrayGetTypeID() {
            return;
        }
        let count = CFArrayGetCount(ax_wins.as_ptr()).min(MAX_AX_WINDOWS_SCAN);
        for i in 0..count {
            let win = CFArrayGetValueAtIndex(ax_wins.as_ptr(), i);
            if win.is_null() {
                continue;
            }
            let _ = AXUIElementSetMessagingTimeout(win, AX_MESSAGING_TIMEOUT_SECS);
            let Some(bounds) = ax_window_bounds(win) else {
                continue;
            };
            if unmatched_targets
                .iter()
                .any(|&target| bounds_approximately_match(bounds, target))
            {
                push_unique_ax_window(&mut ax.windows, probe_ax_window(win));
            }
        }
    }
}

fn active_display_rects() -> Vec<(f64, f64, f64, f64)> {
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    // SAFETY: `ids` has fixed capacity 32; `CGGetActiveDisplayList` writes at most 32 IDs.
    unsafe {
        if CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &raw mut count) != 0 {
            return Vec::new();
        }
        ids[..usize::min(count as usize, ids.len())]
            .iter()
            .map(|&id| {
                let r = CGDisplayBounds(id);
                (r.origin.x, r.origin.y, r.size.width, r.size.height)
            })
            .collect()
    }
}

fn sample_cg_windows() -> Vec<CgWindowSample> {
    // SAFETY: Read-only CoreGraphics window list snapshot (no Screen Recording needed for PID,
    // owner name, layer, alpha, or bounds). Immediately wrapped in `OwnedCf`.
    let Some(list) = OwnedCf::new(unsafe {
        CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        )
    }) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    // SAFETY: Validates `CFArray` / `CFDictionary` type IDs before reading known CoreGraphics keys.
    unsafe {
        if CFGetTypeID(list.as_ptr()) != CFArrayGetTypeID() {
            return out;
        }
        let count = CFArrayGetCount(list.as_ptr());
        for i in 0..count {
            let entry = CFArrayGetValueAtIndex(list.as_ptr(), i);
            if entry.is_null() || CFGetTypeID(entry) != CFDictionaryGetTypeID() {
                continue;
            }
            let Some(owner_pid) = cf_number_i32(CFDictionaryGetValue(entry, kCGWindowOwnerPID))
            else {
                continue;
            };
            let alpha = cf_number_f64(CFDictionaryGetValue(entry, kCGWindowAlpha)).unwrap_or(1.0);
            let layer = cf_number_i32(CFDictionaryGetValue(entry, kCGWindowLayer)).unwrap_or(0);
            let owner_name = cf_string_to_rust(CFDictionaryGetValue(entry, kCGWindowOwnerName))
                .unwrap_or_default();
            let bounds_dict = CFDictionaryGetValue(entry, kCGWindowBounds);
            if bounds_dict.is_null() || CFGetTypeID(bounds_dict) != CFDictionaryGetTypeID() {
                continue;
            }
            let mut rect = CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width: 0.0,
                    height: 0.0,
                },
            };
            if CGRectMakeWithDictionaryRepresentation(bounds_dict, &raw mut rect) == 0 {
                continue;
            }
            out.push(CgWindowSample {
                owner_pid,
                owner_name,
                layer,
                alpha,
                bounds: (
                    rect.origin.x,
                    rect.origin.y,
                    rect.size.width,
                    rect.size.height,
                ),
            });
        }
    }
    out
}

/// Queries the current macOS frontmost application name and whether it is fullscreen.
pub(crate) fn query_mac_foreground_state() -> (Option<String>, bool) {
    let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    let (mut ax, focused_app) = probe_ax_foreground();
    if ax.pid == Some(self_pid) {
        return (ax.app_name, false);
    }
    if ax
        .app_name
        .as_deref()
        .is_none_or(|name| !is_macos_desktop_shell(name))
        && ax
            .windows
            .iter()
            .any(|w| w.ax_fullscreen == AxFullScreenAttr::True)
    {
        return (ax.app_name, true);
    }

    let displays = active_display_rects();
    if displays.is_empty() {
        return (ax.app_name, false);
    }
    let cg_windows = sample_cg_windows();
    if let (Some(pid), Some(app_cf)) = (ax.pid, focused_app.as_ref()) {
        probe_unmatched_full_display_ax_windows(app_cf, pid, &mut ax, &cg_windows, &displays);
    }
    evaluate_macos_foreground(self_pid, &ax, &cg_windows, &displays)
}

/// Lifecycle handle for the macOS foreground app & fullscreen poller thread.
#[derive(Debug)]
pub(crate) struct MacForegroundPoller {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl MacForegroundPoller {
    pub(crate) fn spawn(globals: Arc<MacHookGlobals>) -> Option<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("unbezel-mac-fg".to_owned())
            .spawn(move || poll_loop(&globals, &stop_bg))
            .ok()?;
        Some(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for MacForegroundPoller {
    fn drop(&mut self) {
        if let Ok(mut stopped) = self.stop.0.lock() {
            *stopped = true;
            self.stop.1.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn poll_loop(globals: &Arc<MacHookGlobals>, stop: &Arc<(Mutex<bool>, Condvar)>) {
    let mut last_app: Option<String> = None;
    let mut last_fullscreen = false;
    let mut first_poll = true;

    loop {
        if !first_poll {
            let Ok(guard) = stop.0.lock() else {
                break;
            };
            if *guard {
                break;
            }
            let Ok((guard, _)) = stop.1.wait_timeout(guard, FOREGROUND_POLL_INTERVAL) else {
                break;
            };
            if *guard {
                break;
            }
        }
        first_poll = false;

        let sampled = catch_unwind(AssertUnwindSafe(|| {
            let _pool = AutoreleasePool::push();
            query_mac_foreground_state()
        }));
        let Ok((app_name, fullscreen)) = sampled else {
            continue;
        };

        if app_name != last_app || fullscreen != last_fullscreen {
            let sent = globals
                .dispatcher
                .try_dispatch_unmeasured(PlatformEvent::ForegroundApp {
                    app_name: app_name.clone(),
                    fullscreen,
                });
            if sent {
                last_app = app_name;
                last_fullscreen = fullscreen;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::sync_channel;

    use crate::latency::{HookDispatcher, HookLatencyTracker};

    use super::*;

    #[test]
    fn classify_macos_window_fullscreen_distinguishes_fullscreen_from_zoomed_and_shell() {
        let notch_mbp = vec![(0.0, 0.0, 1728.0, 1117.0)];
        let dual_displays = vec![(0.0, 0.0, 1728.0, 1117.0), (1728.0, 0.0, 2560.0, 1440.0)];

        // 1. Native macOS Fullscreen Space / HTML5 `<video>` fullscreen (even below the 37pt notch).
        assert!(classify_macos_window_fullscreen(
            (0.0, 37.0, 1728.0, 1080.0),
            0,
            "Google Chrome",
            &notch_mbp,
            AxFullScreenAttr::True,
            Some(true),
        ));
        assert!(classify_macos_window_fullscreen(
            (0.0, 0.0, 1728.0, 1117.0),
            0,
            "Safari",
            &notch_mbp,
            AxFullScreenAttr::True,
            Some(false),
        ));

        // 2. Borderless fullscreen video player / game without close button covering a display.
        assert!(classify_macos_window_fullscreen(
            (0.0, 0.0, 1728.0, 1117.0),
            0,
            "IINA",
            &notch_mbp,
            AxFullScreenAttr::Unsupported,
            Some(false),
        ));
        assert!(classify_macos_window_fullscreen(
            (0.0, 0.0, 1728.0, 1117.0),
            0,
            "mpv",
            &notch_mbp,
            AxFullScreenAttr::False,
            Some(false),
        ));
        assert!(classify_macos_window_fullscreen(
            (1728.0, 0.0, 2560.0, 1440.0),
            0,
            "Baldur's Gate 3",
            &dual_displays,
            AxFullScreenAttr::Unknown,
            None,
        ));

        // 3. Elevated presentation window (`layer > 0`) covering the full display.
        assert!(classify_macos_window_fullscreen(
            (0.0, 0.0, 1728.0, 1117.0),
            24,
            "Keynote",
            &notch_mbp,
            AxFullScreenAttr::False,
            Some(false),
        ));

        // 4. Normal zoomed/maximized window sitting below the Menu Bar is NOT fullscreen.
        assert!(!classify_macos_window_fullscreen(
            (0.0, 37.0, 1728.0, 1080.0),
            0,
            "Google Chrome",
            &notch_mbp,
            AxFullScreenAttr::False,
            Some(true),
        ));

        // 5. Desktop shell processes & negative-layer wallpaper backdrops are NEVER fullscreen.
        assert!(!classify_macos_window_fullscreen(
            (0.0, 0.0, 1728.0, 1117.0),
            0,
            "WindowServer",
            &notch_mbp,
            AxFullScreenAttr::True,
            Some(false),
        ));
        assert!(!classify_macos_window_fullscreen(
            (0.0, 0.0, 1728.0, 1117.0),
            -2_147_483_623,
            "Finder",
            &notch_mbp,
            AxFullScreenAttr::Unknown,
            None,
        ));
    }

    #[test]
    fn classify_macos_window_fullscreen_rejects_titled_maximized_even_without_ax_fullscreen() {
        let dual_displays = vec![(0.0, 0.0, 1728.0, 1117.0), (1728.0, 0.0, 2560.0, 1440.0)];

        // Normal titled window stretched 100% on an external monitor with auto-hidden Menu Bar
        // and Dock is NOT fullscreen — even if `AXFullScreen` is unsupported or timed out.
        assert!(!classify_macos_window_fullscreen(
            (1728.0, 0.0, 2560.0, 1440.0),
            0,
            "Code",
            &dual_displays,
            AxFullScreenAttr::False,
            Some(true),
        ));
        assert!(!classify_macos_window_fullscreen(
            (1728.0, 0.0, 2560.0, 1440.0),
            0,
            "IntelliJ IDEA",
            &dual_displays,
            AxFullScreenAttr::Unsupported,
            Some(true),
        ));
        assert!(!classify_macos_window_fullscreen(
            (1728.0, 0.0, 2560.0, 1440.0),
            0,
            "Code",
            &dual_displays,
            AxFullScreenAttr::Unknown,
            Some(true),
        ));
        // Explicitly `AXFullScreen=false` without confirming the window is borderless stays false.
        assert!(!classify_macos_window_fullscreen(
            (1728.0, 0.0, 2560.0, 1440.0),
            0,
            "Code",
            &dual_displays,
            AxFullScreenAttr::False,
            None,
        ));
    }

    #[test]
    fn evaluate_same_pid_multi_window_isolates_focused_attrs_by_bounds() {
        let displays = vec![(0.0, 0.0, 1728.0, 1117.0), (1728.0, 0.0, 2560.0, 1440.0)];

        // Browser main window has `AXFullScreen=false` and a close button, while a separate
        // borderless fullscreen video window from the SAME PID covers display 1.
        let ax_with_video = AxForegroundProbe {
            pid: Some(4200),
            app_name: Some("Google Chrome".to_owned()),
            windows: vec![AxWindowProbe {
                bounds: Some((80.0, 60.0, 1280.0, 860.0)),
                ax_fullscreen: AxFullScreenAttr::False,
                has_close_button: Some(true),
            }],
        };
        let cg_with_video = vec![
            CgWindowSample {
                owner_pid: 4200,
                owner_name: "Google Chrome".to_owned(),
                layer: 0,
                alpha: 1.0,
                bounds: (80.0, 60.0, 1280.0, 860.0),
            },
            CgWindowSample {
                owner_pid: 4200,
                owner_name: "Google Chrome".to_owned(),
                layer: 0,
                alpha: 1.0,
                bounds: (1728.0, 0.0, 2560.0, 1440.0),
            },
        ];
        assert_eq!(
            evaluate_macos_foreground(999, &ax_with_video, &cg_with_video, &displays),
            (Some("Google Chrome".to_owned()), true)
        );

        // Conversely, when the second window of the same PID IS matched in `ax.windows` as a
        // regular titled maximized window (`AXFullScreen=false` + close button), it stays false.
        let mut ax_two_normal = ax_with_video;
        ax_two_normal.windows.push(AxWindowProbe {
            bounds: Some((1728.0, 0.0, 2560.0, 1440.0)),
            ax_fullscreen: AxFullScreenAttr::False,
            has_close_button: Some(true),
        });
        assert_eq!(
            evaluate_macos_foreground(999, &ax_two_normal, &cg_with_video, &displays),
            (Some("Google Chrome".to_owned()), false)
        );
    }

    #[test]
    fn evaluate_ax_fallback_skips_floating_hud_overlays_without_breaking_z_order() {
        let displays = vec![(0.0, 0.0, 1728.0, 1117.0)];
        let no_ax = AxForegroundProbe::default();

        // 1. Floating FPS overlay above a normal-layer fullscreen game -> game is detected.
        let cg_hud_above_game = vec![
            CgWindowSample {
                owner_pid: 700,
                owner_name: "MetalHUD".to_owned(),
                layer: 25,
                alpha: 1.0,
                bounds: (20.0, 20.0, 180.0, 48.0),
            },
            CgWindowSample {
                owner_pid: 800,
                owner_name: "Baldur's Gate 3".to_owned(),
                layer: 0,
                alpha: 1.0,
                bounds: (0.0, 0.0, 1728.0, 1117.0),
            },
        ];
        assert_eq!(
            evaluate_macos_foreground(999, &no_ax, &cg_hud_above_game, &displays),
            (Some("Baldur's Gate 3".to_owned()), true)
        );

        // 2. Floating HUD above an elevated fullscreen presentation (`layer > 0`) -> detected.
        let cg_hud_above_keynote = vec![
            CgWindowSample {
                owner_pid: 700,
                owner_name: "MetalHUD".to_owned(),
                layer: 25,
                alpha: 1.0,
                bounds: (20.0, 20.0, 180.0, 48.0),
            },
            CgWindowSample {
                owner_pid: 810,
                owner_name: "Keynote".to_owned(),
                layer: 24,
                alpha: 1.0,
                bounds: (0.0, 0.0, 1728.0, 1117.0),
            },
        ];
        assert_eq!(
            evaluate_macos_foreground(999, &no_ax, &cg_hud_above_keynote, &displays),
            (Some("Keynote".to_owned()), true)
        );

        // 3. Substantial normal window in front of a background full-display app -> NOT fullscreen.
        let cg_normal_above_bg = vec![
            CgWindowSample {
                owner_pid: 820,
                owner_name: "Safari".to_owned(),
                layer: 0,
                alpha: 1.0,
                bounds: (160.0, 120.0, 1100.0, 740.0),
            },
            CgWindowSample {
                owner_pid: 830,
                owner_name: "IINA".to_owned(),
                layer: 0,
                alpha: 1.0,
                bounds: (0.0, 0.0, 1728.0, 1117.0),
            },
        ];
        assert_eq!(
            evaluate_macos_foreground(999, &no_ax, &cg_normal_above_bg, &displays),
            (Some("Safari".to_owned()), false)
        );
    }

    #[test]
    fn try_dispatch_unmeasured_reports_backpressure_so_poller_retries() {
        let (tx, rx) = sync_channel(1);
        let tracker = Arc::new(HookLatencyTracker::new());
        let dispatcher = HookDispatcher::new(tx, Arc::clone(&tracker));

        assert!(
            dispatcher.try_dispatch_unmeasured(PlatformEvent::ForegroundApp {
                app_name: Some("Safari".to_owned()),
                fullscreen: false,
            })
        );
        assert!(
            !dispatcher.try_dispatch_unmeasured(PlatformEvent::ForegroundApp {
                app_name: Some("Safari".to_owned()),
                fullscreen: true,
            })
        );
        assert_eq!(tracker.snapshot().dropped_events, 1);

        let _ = rx.recv().expect("first event present");
        assert!(
            dispatcher.try_dispatch_unmeasured(PlatformEvent::ForegroundApp {
                app_name: Some("Safari".to_owned()),
                fullscreen: true,
            })
        );
    }

    #[test]
    fn query_mac_foreground_state_executes_cleanly_without_panicking() {
        let _pool = AutoreleasePool::push();
        let (_app, _fs) = query_mac_foreground_state();
    }
}
