//! macOS foreground application & fullscreen state poller (`AppKit`/`NSWorkspace` + `ApplicationServices` + `CoreGraphics`).
//!
//! Emits [`crate::traits::PlatformEvent::ForegroundApp`] whenever the focused application name or
//! fullscreen state changes so `unbezel-core`'s `lock_on_fullscreen` edge resistance locks screen
//! edges during macOS fullscreen video playback and fullscreen apps (matching `win.rs`'s poller).
//!
//! Safety invariants:
//! - Frontmost application PID and name are observed strictly on the macOS main thread via
//!   `NSWorkspace` / `NSApplication` notifications (`mac_foreground.m`) and mirrored into a shared
//!   lock-protected cache (falling back to thread-safe `CGWindowListCopyWindowInfo` Z-order
//!   inference when no main-thread `RunLoop` is active).
//! - NEVER calls `AXUIElementCreateSystemWide()` and NEVER constructs an `AXUIElement` or invokes
//!   `AXUIElementCopyAttributeValue` for Unbezel's own PID. On macOS, `HIServices` short-circuits
//!   same-process AX queries synchronously onto the calling thread, which would re-enter `AppKit`'s
//!   `-[NSWindow accessibilityFocusedUIElement]` -> `accesskit_macos::subclass::focus()` off the
//!   main thread, racing with the main thread's non-`Sync` `RefCell` and aborting with `SIGABRT`.
//! - Wraps every owned `CFTypeRef` in RAII [`OwnedCf`].
//! - Sets bounded `AXUIElementSetMessagingTimeout` strictly on per-app / per-window AX objects
//!   (never mutating the process-wide system AX timeout).
//! - Drains an `AutoreleasePool` and catches panics on every poll iteration and C callback.
//! - Excludes Unbezel's own process PID so Unbezel's full-display `SlideViewport` / Privacy Curtain
//!   never self-locks edges.

use std::{
    ffi::{CStr, CString, c_char, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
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
const FRONTMOST_HINT_REFRESH_AGE: Duration = Duration::from_millis(1500);
const FRONTMOST_HINT_TTL: Duration = Duration::from_secs(4);
const MAX_CONSECUTIVE_STALE_RETRIES: u32 = 8;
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
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetValue(value: AXValueRef, the_type: u32, value_ptr: *mut c_void) -> u8;
}

// Implemented in `mac_foreground.m` (archived into `libunbezel_mac_sck.a` by `build.rs`).
unsafe extern "C" {
    fn unbezel_mac_fg_observer_start(
        callback: unsafe extern "C" fn(i32, *const c_char, bool, bool),
    ) -> u64;
    fn unbezel_mac_fg_observer_request_refresh(generation: u64);
    fn unbezel_mac_fg_observer_stop(generation: u64);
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrontmostAppHint {
    pub(crate) pid: i32,
    pub(crate) app_name: Option<String>,
}

/// Single synchronization boundary serializing frontmost cache publication, `change_seq` /
/// `wake_seq` advancement, refresh throttling, and final stale-check + non-blocking event dispatch.
#[derive(Debug, Default)]
struct FrontmostSyncState {
    frontmost: Option<FrontmostAppHint>,
    /// Timestamp of the last observer update (including negative `nil` responses, which throttle
    /// subsequent refresh requests without marking in-flight CG fallback samples stale).
    updated_at: Option<Instant>,
    /// Timestamp of the last async refresh request sent to the macOS main queue.
    last_refresh_request_at: Option<Instant>,
    /// Incremented ONLY when `frontmost` changes identity (`A -> B`, `Some -> None`, `None -> Some`).
    change_seq: u64,
    /// Incremented when the poller should wake early (frontmost change or `force_wake` Space event).
    wake_seq: u64,
    stopped: bool,
}

impl FrontmostSyncState {
    fn publish_observation(
        &mut self,
        next: Option<FrontmostAppHint>,
        now: Instant,
        force_wake: bool,
    ) -> bool {
        let changed = self.frontmost != next;
        self.frontmost = next;
        self.updated_at = Some(now);
        if changed {
            self.change_seq = self.change_seq.wrapping_add(1);
            self.wake_seq = self.wake_seq.wrapping_add(1);
            true
        } else if force_wake {
            self.wake_seq = self.wake_seq.wrapping_add(1);
            true
        } else {
            false
        }
    }

    fn clear_cache_only(&mut self) {
        self.frontmost = None;
        self.updated_at = None;
        self.last_refresh_request_at = None;
    }

    /// Evaluates the currently cached frontmost hint at `now` and decides whether a throttled
    /// main-queue refresh should be requested.
    fn begin_sample_at(
        &mut self,
        now: Instant,
        refresh_age: Duration,
        ttl: Duration,
    ) -> (u64, Option<FrontmostAppHint>, bool) {
        let hint = match (&self.frontmost, self.updated_at) {
            (Some(hint), Some(ts)) if now.saturating_duration_since(ts) <= ttl => {
                Some(hint.clone())
            }
            _ => None,
        };
        let cache_stale_for_refresh = self
            .updated_at
            .is_none_or(|ts| now.saturating_duration_since(ts) >= refresh_age);
        let refresh_cooldown_elapsed = self
            .last_refresh_request_at
            .is_none_or(|ts| now.saturating_duration_since(ts) >= refresh_age);
        let should_request_refresh = cache_stale_for_refresh && refresh_cooldown_elapsed;
        if should_request_refresh {
            self.last_refresh_request_at = Some(now);
        }
        (self.change_seq, hint, should_request_refresh)
    }
}

type SharedFrontmostState = Arc<(Mutex<FrontmostSyncState>, Condvar)>;

static FRONTMOST_STATE: OnceLock<SharedFrontmostState> = OnceLock::new();

fn global_frontmost_state() -> &'static SharedFrontmostState {
    FRONTMOST_STATE
        .get_or_init(|| Arc::new((Mutex::new(FrontmostSyncState::default()), Condvar::new())))
}

fn publish_frontmost_observation(
    state: &SharedFrontmostState,
    next: Option<FrontmostAppHint>,
    now: Instant,
    force_wake: bool,
) {
    let should_notify = state
        .0
        .lock()
        .is_ok_and(|mut guard| guard.publish_observation(next, now, force_wake));
    if should_notify {
        state.1.notify_all();
    }
}

/// Objective-C callback invoked on the macOS main thread by `mac_foreground.m` whenever the
/// active application or Space changes.
///
/// - `pid > 0`: updates/refreshes the cached frontmost application.
/// - `pid == 0`: explicitly clears the cached entry (e.g. `frontmostApplication == nil`);
///   consecutive unchanged `nil` responses only refresh `updated_at` and never advance
///   `change_seq`, so CoreGraphics fallback sampling is never starved.
unsafe extern "C" fn on_mac_frontmost_app_changed(
    pid: i32,
    name_utf8: *const c_char,
    force_wake: bool,
    finder: bool,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        super::finder::front_changed(finder, force_wake);
        if pid < 0 {
            return;
        }
        let next = if pid == 0 {
            None
        } else {
            let app_name = if name_utf8.is_null() {
                None
            } else {
                // SAFETY: Objective-C passes a valid NUL-terminated UTF-8 string for the duration
                // of this synchronous callback (or NULL when unavailable).
                unsafe { CStr::from_ptr(name_utf8) }
                    .to_str()
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            Some(FrontmostAppHint { pid, app_name })
        };
        publish_frontmost_observation(global_frontmost_state(), next, Instant::now(), force_wake);
    }));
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
            || win.alpha <= 0.01
            || win.layer < 0
            || is_macos_desktop_shell(&win.owner_name)
            || !rect_is_finite(win.bounds)
        {
            continue;
        }
        if win.owner_pid == self_pid {
            // Skip Unbezel's elevated non-activating overlays (SlideViewport, EdgeGlow, Privacy
            // Curtain) and tiny helper windows so they never shadow an underlying fullscreen app.
            // If a substantial normal-layer (`layer == 0`) Unbezel window sits in front before any
            // other app anchors, stop immediately with `fullscreen = false`.
            if anchored_pid.is_none()
                && win.layer == 0
                && win.bounds.2 >= MIN_FOREGROUND_WINDOW_W
                && win.bounds.3 >= MIN_FOREGROUND_WINDOW_H
            {
                let name = if win.owner_name.is_empty() {
                    Some("Unbezel".to_owned())
                } else {
                    Some(win.owner_name.clone())
                };
                return (name, false);
            }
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

/// Encapsulated external-process Accessibility handles.
///
/// Keeping all `AXUIElementCreateApplication`, `AXUIElementCopyAttributeValue`, and raw-pointer
/// helpers private inside this submodule ensures no caller in `mac_foreground.rs` can bypass
/// external-PID validation or invoke AX attribute queries on Unbezel's own PID.
mod external_ax {
    use std::{marker::PhantomData, ptr};

    use super::{
        AX_MESSAGING_TIMEOUT_SECS, AXUIElementRef, CFArrayGetCount, CFArrayGetTypeID,
        CFArrayGetValueAtIndex, CFGetTypeID, CFStringRef, CFTypeRef, K_AX_ERROR_SUCCESS, OwnedCf,
        cf_string_from_str,
    };

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXUIElementGetTypeID() -> usize;
        fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> i32;
        fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
        fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32) -> i32;
        fn AXUIElementCopyAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> i32;
    }

    /// An `AXUIElementRef` handle guaranteed to belong to an external process (`pid > 0`, distinct
    /// from both the caller's `self_pid` and `std::process::id()`).
    pub(super) struct ExternalAxElement {
        handle: OwnedCf,
        self_pid: i32,
    }

    /// Borrowed child `AXUIElementRef` (e.g. an `AXWindow` entry inside an external application's
    /// `AXWindows` array) verified to be a valid `AXUIElement` owned by an external PID.
    pub(super) struct ExternalAxWindowRef<'a> {
        raw: AXUIElementRef,
        _owner: PhantomData<&'a ExternalAxElement>,
    }

    /// Verifies local CoreFoundation type and owning PID of any child AX handle before allowing
    /// attribute queries on it. Neither `CFGetTypeID` nor `AXUIElementGetPid` invokes `AppKit`.
    fn is_verified_external_ax_handle(raw: AXUIElementRef, self_pid: i32) -> bool {
        if raw.is_null() {
            return false;
        }
        let actual_self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
        // SAFETY: `raw` is non-null; `CFGetTypeID` and `AXUIElementGetPid` inspect local handle
        // metadata without issuing in-process AppKit/AccessKit callbacks.
        unsafe {
            if CFGetTypeID(raw) != AXUIElementGetTypeID() {
                return false;
            }
            let mut pid: i32 = 0;
            if AXUIElementGetPid(raw, &raw mut pid) != K_AX_ERROR_SUCCESS {
                return false;
            }
            pid > 0 && pid != self_pid && pid != actual_self_pid
        }
    }

    impl ExternalAxElement {
        /// Constructs a per-application AX handle strictly for an external process.
        ///
        /// Rejects non-positive PIDs and Unbezel's own PID (checked against both `self_pid` and
        /// `std::process::id()`) before calling `AXUIElementCreateApplication`.
        pub(super) fn for_external_app(target_pid: i32, self_pid: i32) -> Option<Self> {
            let actual_self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
            if target_pid <= 0 || target_pid == self_pid || target_pid == actual_self_pid {
                return None;
            }
            // SAFETY: `target_pid` is strictly positive and verified distinct from both `self_pid`
            // and `std::process::id()`, so `HIServices` routes AX queries out-of-process via Mach.
            let handle = OwnedCf::new(unsafe { AXUIElementCreateApplication(target_pid) })?;
            // SAFETY: Valid per-application AXUIElement handle; timeout applies only to this handle.
            unsafe {
                let _ = AXUIElementSetMessagingTimeout(handle.as_ptr(), AX_MESSAGING_TIMEOUT_SECS);
            }
            Some(Self { handle, self_pid })
        }

        fn copy_attr_raw_ptr(element: AXUIElementRef, attr: &str) -> (i32, Option<OwnedCf>) {
            let Some(key) = cf_string_from_str(attr) else {
                return (-1, None);
            };
            let mut val: CFTypeRef = ptr::null();
            // SAFETY: `element` originates from a verified external-process `ExternalAxElement`
            // or `ExternalAxWindowRef` and `key` is a valid `CFStringRef`.
            let rc = unsafe { AXUIElementCopyAttributeValue(element, key.as_ptr(), &raw mut val) };
            if rc != K_AX_ERROR_SUCCESS {
                return (rc, None);
            }
            (rc, OwnedCf::new(val))
        }

        pub(super) fn copy_attr_raw(&self, attr: &str) -> (i32, Option<OwnedCf>) {
            Self::copy_attr_raw_ptr(self.handle.as_ptr(), attr)
        }

        pub(super) fn copy_attr(&self, attr: &str) -> Option<OwnedCf> {
            self.copy_attr_raw(attr).1
        }

        pub(super) fn copy_child_element(&self, attr: &str) -> Option<Self> {
            let child = self.copy_attr(attr)?;
            if !is_verified_external_ax_handle(child.as_ptr(), self.self_pid) {
                return None;
            }
            // SAFETY: Verified external-process `AXUIElementRef`.
            unsafe {
                let _ = AXUIElementSetMessagingTimeout(child.as_ptr(), AX_MESSAGING_TIMEOUT_SECS);
            }
            Some(Self {
                handle: child,
                self_pid: self.self_pid,
            })
        }

        pub(super) fn for_each_window(
            &self,
            max_scan: isize,
            mut visit: impl FnMut(&ExternalAxWindowRef<'_>),
        ) {
            let Some(ax_wins) = self.copy_attr("AXWindows") else {
                return;
            };
            // SAFETY: Verifies `CFArray` type ID, bounds, and each child element's AX type +
            // external PID before allowing attribute reads.
            unsafe {
                if CFGetTypeID(ax_wins.as_ptr()) != CFArrayGetTypeID() {
                    return;
                }
                let count = CFArrayGetCount(ax_wins.as_ptr()).min(max_scan);
                for i in 0..count {
                    let raw_win = CFArrayGetValueAtIndex(ax_wins.as_ptr(), i);
                    if !is_verified_external_ax_handle(raw_win, self.self_pid) {
                        continue;
                    }
                    let _ = AXUIElementSetMessagingTimeout(raw_win, AX_MESSAGING_TIMEOUT_SECS);
                    let win = ExternalAxWindowRef {
                        raw: raw_win,
                        _owner: PhantomData,
                    };
                    visit(&win);
                }
            }
        }

        pub(super) fn as_window_ref(&self) -> ExternalAxWindowRef<'_> {
            ExternalAxWindowRef {
                raw: self.handle.as_ptr(),
                _owner: PhantomData,
            }
        }

        #[cfg(test)]
        pub(super) fn raw_ptr_for_test(&self) -> AXUIElementRef {
            self.handle.as_ptr()
        }
    }

    impl ExternalAxWindowRef<'_> {
        pub(super) fn copy_attr_raw(&self, attr: &str) -> (i32, Option<OwnedCf>) {
            ExternalAxElement::copy_attr_raw_ptr(self.raw, attr)
        }

        pub(super) fn copy_attr(&self, attr: &str) -> Option<OwnedCf> {
            self.copy_attr_raw(attr).1
        }
    }

    #[cfg(test)]
    pub(super) fn verify_child_handle_for_test(raw: AXUIElementRef, self_pid: i32) -> bool {
        is_verified_external_ax_handle(raw, self_pid)
    }
}

use external_ax::{ExternalAxElement, ExternalAxWindowRef};

fn ax_window_bounds(win: &ExternalAxWindowRef<'_>) -> Option<(f64, f64, f64, f64)> {
    let pos_cf = win.copy_attr("AXPosition")?;
    let size_cf = win.copy_attr("AXSize")?;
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

fn probe_ax_window(win: &ExternalAxWindowRef<'_>) -> AxWindowProbe {
    let bounds = ax_window_bounds(win);
    let ax_fullscreen = match win.copy_attr_raw("AXFullScreen") {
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
    let has_close_button = match win.copy_attr_raw("AXCloseButton") {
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

/// Infers the frontmost visible application from the front-to-back `CoreGraphics` window snapshot
/// when no main-thread `NSWorkspace` observation has been delivered yet (e.g. startup window or
/// headless test/CLI environments without an `AppKit` `RunLoop`).
fn infer_frontmost_from_cg_windows(
    self_pid: i32,
    cg_windows: &[CgWindowSample],
    displays: &[(f64, f64, f64, f64)],
) -> Option<FrontmostAppHint> {
    for win in cg_windows {
        if win.owner_pid <= 0
            || win.alpha <= 0.01
            || win.layer < 0
            || is_macos_desktop_shell(&win.owner_name)
            || !rect_is_finite(win.bounds)
        {
            continue;
        }
        if win.owner_pid == self_pid {
            if win.layer == 0
                && win.bounds.2 >= MIN_FOREGROUND_WINDOW_W
                && win.bounds.3 >= MIN_FOREGROUND_WINDOW_H
            {
                let app_name = if win.owner_name.is_empty() {
                    Some("Unbezel".to_owned())
                } else {
                    Some(win.owner_name.clone())
                };
                return Some(FrontmostAppHint {
                    pid: self_pid,
                    app_name,
                });
            }
            continue;
        }
        if win.layer > 0 {
            if bounds_covers_any_display(win.bounds, displays) {
                let app_name = (!win.owner_name.is_empty()).then(|| win.owner_name.clone());
                return Some(FrontmostAppHint {
                    pid: win.owner_pid,
                    app_name,
                });
            }
            continue;
        }
        if win.bounds.2 < MIN_FOREGROUND_WINDOW_W || win.bounds.3 < MIN_FOREGROUND_WINDOW_H {
            continue;
        }
        let app_name = (!win.owner_name.is_empty()).then(|| win.owner_name.clone());
        return Some(FrontmostAppHint {
            pid: win.owner_pid,
            app_name,
        });
    }
    None
}

/// Probes Accessibility window attributes for an explicit external process ID.
///
/// Delegates handle creation to [`ExternalAxElement::for_external_app`], which enforces
/// `target_pid > 0 && target_pid != self_pid && target_pid != std::process::id()`.
fn probe_ax_for_pid(
    target_pid: i32,
    self_pid: i32,
    hint_app_name: Option<String>,
) -> (AxForegroundProbe, Option<ExternalAxElement>) {
    let mut out = AxForegroundProbe {
        pid: (target_pid > 0).then_some(target_pid),
        app_name: hint_app_name,
        windows: Vec::new(),
    };
    let Some(focused_app) = ExternalAxElement::for_external_app(target_pid, self_pid) else {
        return (out, None);
    };
    if out.app_name.is_none()
        && let Some(title_cf) = focused_app.copy_attr("AXTitle")
        && let Some(title) = cf_string_to_rust(title_cf.as_ptr())
        && !title.is_empty()
    {
        out.app_name = Some(title);
    }
    if let Some(focused_win) = focused_app.copy_child_element("AXFocusedWindow") {
        push_unique_ax_window(
            &mut out.windows,
            probe_ax_window(&focused_win.as_window_ref()),
        );
    }
    if let Some(main_win) = focused_app.copy_child_element("AXMainWindow") {
        push_unique_ax_window(&mut out.windows, probe_ax_window(&main_win.as_window_ref()));
    }
    (out, Some(focused_app))
}

/// Supplements `ax.windows` from `AXWindows` only when the foreground PID owns a full-display
/// `layer == 0` CG window that did not match `AXFocusedWindow`/`AXMainWindow` (e.g. multi-monitor
/// browser with a maximized second window or separate fullscreen video window).
fn probe_unmatched_full_display_ax_windows(
    focused_app: &ExternalAxElement,
    active_pid: i32,
    self_pid: i32,
    ax: &mut AxForegroundProbe,
    cg_windows: &[CgWindowSample],
    displays: &[(f64, f64, f64, f64)],
) {
    if active_pid <= 0 || active_pid == self_pid {
        return;
    }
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
    focused_app.for_each_window(MAX_AX_WINDOWS_SCAN, |win| {
        let Some(bounds) = ax_window_bounds(win) else {
            return;
        };
        if unmatched_targets
            .iter()
            .any(|&target| bounds_approximately_match(bounds, target))
        {
            push_unique_ax_window(&mut ax.windows, probe_ax_window(win));
        }
    });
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

fn resolve_mac_foreground_state<SD, SC, P, S>(
    self_pid: i32,
    frontmost_hint: Option<FrontmostAppHint>,
    mut sample_displays: SD,
    mut sample_cg: SC,
    mut probe_ax: P,
    mut supplement_ax: S,
) -> (Option<String>, bool)
where
    SD: FnMut() -> Vec<(f64, f64, f64, f64)>,
    SC: FnMut() -> Vec<CgWindowSample>,
    P: FnMut(i32, Option<String>) -> (AxForegroundProbe, Option<ExternalAxElement>),
    S: FnMut(
        &ExternalAxElement,
        i32,
        i32,
        &mut AxForegroundProbe,
        &[CgWindowSample],
        &[(f64, f64, f64, f64)],
    ),
{
    if let Some(hint) = frontmost_hint {
        if hint.pid == self_pid {
            return (hint.app_name.or_else(|| Some("Unbezel".to_owned())), false);
        }
        if hint.pid > 0 {
            let (mut ax, focused_app) = probe_ax(hint.pid, hint.app_name);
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
            let displays = sample_displays();
            if displays.is_empty() {
                return (ax.app_name, false);
            }
            let cg_windows = sample_cg();
            if let (Some(pid), Some(app_cf)) = (ax.pid, focused_app.as_ref())
                && pid != self_pid
            {
                supplement_ax(app_cf, pid, self_pid, &mut ax, &cg_windows, &displays);
            }
            return evaluate_macos_foreground(self_pid, &ax, &cg_windows, &displays);
        }
    }

    let displays = sample_displays();
    if displays.is_empty() {
        return (None, false);
    }
    let cg_windows = sample_cg();
    if let Some(inferred) = infer_frontmost_from_cg_windows(self_pid, &cg_windows, &displays) {
        if inferred.pid == self_pid {
            return (
                inferred.app_name.or_else(|| Some("Unbezel".to_owned())),
                false,
            );
        }
        let (mut ax, focused_app) = probe_ax(inferred.pid, inferred.app_name);
        if let (Some(pid), Some(app_cf)) = (ax.pid, focused_app.as_ref())
            && pid != self_pid
        {
            supplement_ax(app_cf, pid, self_pid, &mut ax, &cg_windows, &displays);
        }
        return evaluate_macos_foreground(self_pid, &ax, &cg_windows, &displays);
    }

    evaluate_macos_foreground(
        self_pid,
        &AxForegroundProbe::default(),
        &cg_windows,
        &displays,
    )
}

fn query_mac_foreground_with_hint(hint: Option<FrontmostAppHint>) -> (Option<String>, bool) {
    let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    resolve_mac_foreground_state(
        self_pid,
        hint,
        active_display_rects,
        sample_cg_windows,
        |target_pid, app_name| probe_ax_for_pid(target_pid, self_pid, app_name),
        probe_unmatched_full_display_ax_windows,
    )
}

/// Queries the current macOS frontmost application name and whether it is fullscreen.
#[cfg(test)]
pub(crate) fn query_mac_foreground_state() -> (Option<String>, bool) {
    let hint = global_frontmost_state()
        .0
        .lock()
        .ok()
        .and_then(|mut guard| {
            guard
                .begin_sample_at(
                    Instant::now(),
                    FRONTMOST_HINT_REFRESH_AGE,
                    FRONTMOST_HINT_TTL,
                )
                .1
        });
    query_mac_foreground_with_hint(hint)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollStepOutcome {
    Dispatched,
    Unchanged,
    Backpressured,
    StaleRetry,
    Stopped,
}

/// Atomically snapshots the frontmost hint + `change_seq`, samples outside the lock, then
/// re-validates `change_seq` and performs the non-blocking `try_dispatch_unmeasured` under the
/// same synchronization boundary as `publish_frontmost_observation`.
fn poll_step_with_stale_check<R, Q>(
    dispatcher: &crate::latency::HookDispatcher,
    state: &SharedFrontmostState,
    last_app: &mut Option<String>,
    last_fullscreen: &mut bool,
    now: Instant,
    mut request_refresh: R,
    mut query: Q,
) -> PollStepOutcome
where
    R: FnMut(),
    Q: FnMut(Option<FrontmostAppHint>) -> Option<(Option<String>, bool)>,
{
    let (start_change_seq, hint, should_request_refresh) = {
        let Ok(mut guard) = state.0.lock() else {
            return PollStepOutcome::Stopped;
        };
        if guard.stopped {
            return PollStepOutcome::Stopped;
        }
        guard.begin_sample_at(now, FRONTMOST_HINT_REFRESH_AGE, FRONTMOST_HINT_TTL)
    };

    if should_request_refresh {
        request_refresh();
    }

    let Some((app_name, fullscreen)) = query(hint) else {
        return PollStepOutcome::Unchanged;
    };

    // Hold the same mutex across final `change_seq` validation and non-blocking `try_send` so a
    // concurrent frontmost change cannot slip between validation and enqueueing an obsolete state.
    let Ok(guard) = state.0.lock() else {
        return PollStepOutcome::Stopped;
    };
    if guard.stopped {
        return PollStepOutcome::Stopped;
    }
    if guard.change_seq != start_change_seq {
        return PollStepOutcome::StaleRetry;
    }
    if app_name == *last_app && fullscreen == *last_fullscreen {
        return PollStepOutcome::Unchanged;
    }

    let sent = dispatcher.try_dispatch_unmeasured(PlatformEvent::ForegroundApp {
        app_name: app_name.clone(),
        fullscreen,
    });
    drop(guard);

    if sent {
        *last_app = app_name;
        *last_fullscreen = fullscreen;
        PollStepOutcome::Dispatched
    } else {
        PollStepOutcome::Backpressured
    }
}

/// Lifecycle handle for the macOS foreground app & fullscreen poller thread.
#[derive(Debug)]
pub(crate) struct MacForegroundPoller {
    state: SharedFrontmostState,
    observer_gen: u64,
    thread: Option<JoinHandle<()>>,
}

impl MacForegroundPoller {
    pub(crate) fn spawn(globals: Arc<MacHookGlobals>) -> Option<Self> {
        let state = Arc::clone(global_frontmost_state());
        if let Ok(mut guard) = state.0.lock() {
            guard.stopped = false;
            guard.clear_cache_only();
        }
        // SAFETY: Registers a main-thread NSWorkspace/NSApplication observer whose C callback
        // wraps all Rust execution in `catch_unwind` and performs no AppKit calls.
        let observer_gen = unsafe { unbezel_mac_fg_observer_start(on_mac_frontmost_app_changed) };

        let state_bg = Arc::clone(&state);
        let Ok(thread) = thread::Builder::new()
            .name("unbezel-mac-fg".to_owned())
            .spawn(move || poll_loop(&globals, &state_bg, observer_gen))
        else {
            if observer_gen != 0 {
                // SAFETY: Matches the generation returned by `unbezel_mac_fg_observer_start`.
                unsafe { unbezel_mac_fg_observer_stop(observer_gen) };
            }
            if let Ok(mut guard) = state.0.lock() {
                guard.clear_cache_only();
            }
            return None;
        };
        Some(Self {
            state,
            observer_gen,
            thread: Some(thread),
        })
    }
}

impl Drop for MacForegroundPoller {
    fn drop(&mut self) {
        if self.observer_gen != 0 {
            // SAFETY: Unregisters the observer generation created in `MacForegroundPoller::spawn`.
            unsafe { unbezel_mac_fg_observer_stop(self.observer_gen) };
        }
        if let Ok(mut guard) = self.state.0.lock() {
            guard.stopped = true;
            guard.clear_cache_only();
            self.state.1.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn poll_loop(globals: &Arc<MacHookGlobals>, state: &SharedFrontmostState, observer_gen: u64) {
    let mut last_app: Option<String> = None;
    let mut last_fullscreen = false;
    let mut first_poll = true;
    let mut seen_wake_seq = 0u64;
    let mut consecutive_stale_retries = 0u32;
    let mut force_backoff = false;

    loop {
        if !first_poll && (consecutive_stale_retries == 0 || force_backoff) {
            let Ok(mut guard) = state.0.lock() else {
                break;
            };
            if guard.stopped {
                break;
            }
            if force_backoff || guard.wake_seq == seen_wake_seq {
                let Ok((next_guard, _)) = state.1.wait_timeout(guard, FOREGROUND_POLL_INTERVAL)
                else {
                    break;
                };
                guard = next_guard;
                if guard.stopped {
                    break;
                }
            }
            seen_wake_seq = guard.wake_seq;
            force_backoff = false;
        } else if let Ok(guard) = state.0.lock() {
            if guard.stopped {
                break;
            }
            seen_wake_seq = guard.wake_seq;
        }
        first_poll = false;

        let outcome = poll_step_with_stale_check(
            &globals.dispatcher,
            state,
            &mut last_app,
            &mut last_fullscreen,
            Instant::now(),
            || {
                if observer_gen != 0 {
                    // SAFETY: Requests a deduplicated, non-blocking main-queue refresh of
                    // `NSWorkspace.sharedWorkspace.frontmostApplication` for this generation.
                    unsafe { unbezel_mac_fg_observer_request_refresh(observer_gen) };
                }
            },
            |hint| {
                catch_unwind(AssertUnwindSafe(|| {
                    let _pool = AutoreleasePool::push();
                    query_mac_foreground_with_hint(hint)
                }))
                .ok()
            },
        );
        match outcome {
            PollStepOutcome::Stopped => break,
            PollStepOutcome::StaleRetry => {
                consecutive_stale_retries = consecutive_stale_retries.saturating_add(1);
                if consecutive_stale_retries >= MAX_CONSECUTIVE_STALE_RETRIES {
                    consecutive_stale_retries = 0;
                    force_backoff = true;
                }
            }
            PollStepOutcome::Dispatched
            | PollStepOutcome::Unchanged
            | PollStepOutcome::Backpressured => {
                consecutive_stale_retries = 0;
                force_backoff = false;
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
    fn evaluate_fallback_cg_handles_self_normal_window_vs_self_overlay_above_fullscreen() {
        let displays = vec![(0.0, 0.0, 1728.0, 1117.0)];
        let no_ax = AxForegroundProbe::default();

        // 1. Unbezel's own normal desktop window (`layer == 0`) sitting in front of a background
        // fullscreen app must anchor on Unbezel and return `fullscreen = false`, never leaking the
        // background fullscreen app through.
        let cg_self_main_above_fullscreen = vec![
            CgWindowSample {
                owner_pid: 999,
                owner_name: "Unbezel".to_owned(),
                layer: 0,
                alpha: 1.0,
                bounds: (200.0, 140.0, 960.0, 680.0),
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
            evaluate_macos_foreground(999, &no_ax, &cg_self_main_above_fullscreen, &displays),
            (Some("Unbezel".to_owned()), false)
        );

        // 2. Unbezel's own elevated non-activating overlay (`layer > 0`, e.g. SlideViewport /
        // EdgeGlow / Privacy Curtain) above a fullscreen app must be skipped so the underlying
        // fullscreen app is still detected.
        let cg_self_overlay_above_fullscreen = vec![
            CgWindowSample {
                owner_pid: 999,
                owner_name: "Unbezel".to_owned(),
                layer: 25,
                alpha: 1.0,
                bounds: (0.0, 0.0, 1728.0, 1117.0),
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
            evaluate_macos_foreground(999, &no_ax, &cg_self_overlay_above_fullscreen, &displays),
            (Some("IINA".to_owned()), true)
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
    fn probe_ax_for_pid_refuses_self_pid_and_non_positive_pids_on_background_thread() {
        let self_pid = i32::try_from(std::process::id()).expect("valid current pid");
        let handle = thread::Builder::new()
            .name("test-mac-fg-bg".to_owned())
            .spawn(move || {
                let _pool = AutoreleasePool::push();
                for invalid_pid in [self_pid, 0, -1, i32::MIN] {
                    let (probe, handle) =
                        probe_ax_for_pid(invalid_pid, self_pid, Some("Unbezel".to_owned()));
                    assert!(
                        handle.is_none(),
                        "must never construct an AXUIElement handle for pid={invalid_pid}"
                    );
                    assert!(probe.windows.is_empty());
                    if invalid_pid == self_pid {
                        assert_eq!(probe.pid, Some(self_pid));
                        assert_eq!(probe.app_name.as_deref(), Some("Unbezel"));
                    } else {
                        assert_eq!(probe.pid, None);
                    }
                }
            })
            .expect("spawn background thread");
        handle.join().expect("background thread completed cleanly");
    }

    #[test]
    fn resolve_mac_foreground_skips_all_ax_and_cg_when_frontmost_is_self_pid() {
        let self_pid = 999;
        let mut display_calls = 0usize;
        let mut cg_calls = 0usize;
        let mut ax_calls = 0usize;
        let mut supplement_calls = 0usize;

        let res = resolve_mac_foreground_state(
            self_pid,
            Some(FrontmostAppHint {
                pid: self_pid,
                app_name: Some("Unbezel".to_owned()),
            }),
            || {
                display_calls += 1;
                vec![(0.0, 0.0, 1728.0, 1117.0)]
            },
            || {
                cg_calls += 1;
                Vec::new()
            },
            |target_pid, _name| {
                ax_calls += 1;
                panic!("must never probe AX for self_pid (got {target_pid})");
            },
            |_cf, _pid, _self_pid, _ax, _cg, _displays| {
                supplement_calls += 1;
            },
        );

        assert_eq!(res, (Some("Unbezel".to_owned()), false));
        assert_eq!(ax_calls, 0);
        assert_eq!(display_calls, 0);
        assert_eq!(cg_calls, 0);
        assert_eq!(supplement_calls, 0);

        // Missing app name on `self_pid` falls back to `"Unbezel"`.
        let res_unnamed = resolve_mac_foreground_state(
            self_pid,
            Some(FrontmostAppHint {
                pid: self_pid,
                app_name: None,
            }),
            Vec::new,
            Vec::new,
            |_, _| panic!("must never probe AX for self_pid"),
            |_, _, _, _, _, _| {},
        );
        assert_eq!(res_unnamed, (Some("Unbezel".to_owned()), false));
    }

    #[test]
    fn resolve_mac_foreground_targets_only_external_pid_across_transitions() {
        let self_pid = 999;
        let chrome_pid = 4200;
        let displays = vec![(0.0, 0.0, 1728.0, 1117.0)];
        let mut probed_pids = Vec::new();

        // 1. External app in native macOS Fullscreen Space -> AX probed only for `chrome_pid`.
        let res_fs = resolve_mac_foreground_state(
            self_pid,
            Some(FrontmostAppHint {
                pid: chrome_pid,
                app_name: Some("Google Chrome".to_owned()),
            }),
            || displays.clone(),
            Vec::new,
            |target_pid, name| {
                assert_ne!(target_pid, self_pid);
                probed_pids.push(target_pid);
                (
                    AxForegroundProbe {
                        pid: Some(target_pid),
                        app_name: name,
                        windows: vec![AxWindowProbe {
                            bounds: Some((0.0, 37.0, 1728.0, 1080.0)),
                            ax_fullscreen: AxFullScreenAttr::True,
                            has_close_button: Some(true),
                        }],
                    },
                    None,
                )
            },
            |_, _, _, _, _, _| {},
        );
        assert_eq!(res_fs, (Some("Google Chrome".to_owned()), true));
        assert_eq!(probed_pids, vec![chrome_pid]);

        // 2. Switch focus back to Unbezel -> zero AX calls, immediately unlocks fullscreen.
        let res_self = resolve_mac_foreground_state(
            self_pid,
            Some(FrontmostAppHint {
                pid: self_pid,
                app_name: Some("Unbezel".to_owned()),
            }),
            || displays.clone(),
            Vec::new,
            |target_pid, _| {
                probed_pids.push(target_pid);
                (AxForegroundProbe::default(), None)
            },
            |_, _, _, _, _, _| {},
        );
        assert_eq!(res_self, (Some("Unbezel".to_owned()), false));
        assert_eq!(probed_pids, vec![chrome_pid]);

        // 3. Switch to external app without AX windows (e.g. borderless player) -> falls back to CG.
        let res_borderless = resolve_mac_foreground_state(
            self_pid,
            Some(FrontmostAppHint {
                pid: 4300,
                app_name: Some("IINA".to_owned()),
            }),
            || displays.clone(),
            || {
                vec![CgWindowSample {
                    owner_pid: 4300,
                    owner_name: "IINA".to_owned(),
                    layer: 0,
                    alpha: 1.0,
                    bounds: (0.0, 0.0, 1728.0, 1117.0),
                }]
            },
            |target_pid, name| {
                assert_ne!(target_pid, self_pid);
                probed_pids.push(target_pid);
                (
                    AxForegroundProbe {
                        pid: Some(target_pid),
                        app_name: name,
                        windows: Vec::new(),
                    },
                    None,
                )
            },
            |_, _, _, _, _, _| {},
        );
        assert_eq!(res_borderless, (Some("IINA".to_owned()), true));
        assert_eq!(probed_pids, vec![chrome_pid, 4300]);
    }

    #[test]
    fn resolve_mac_foreground_cg_fallback_guards_self_pid_and_skips_self_overlay() {
        let self_pid = 999;
        let displays = vec![(0.0, 0.0, 1728.0, 1117.0)];

        // 1. No NSWorkspace hint yet, Unbezel normal window is frontmost -> 0 AX calls.
        let mut ax_calls = 0usize;
        let res_self_front = resolve_mac_foreground_state(
            self_pid,
            None,
            || displays.clone(),
            || {
                vec![
                    CgWindowSample {
                        owner_pid: self_pid,
                        owner_name: "Unbezel".to_owned(),
                        layer: 0,
                        alpha: 1.0,
                        bounds: (120.0, 90.0, 960.0, 680.0),
                    },
                    CgWindowSample {
                        owner_pid: 830,
                        owner_name: "IINA".to_owned(),
                        layer: 0,
                        alpha: 1.0,
                        bounds: (0.0, 0.0, 1728.0, 1117.0),
                    },
                ]
            },
            |target_pid, _| {
                ax_calls += 1;
                panic!(
                    "CG fallback must never probe AX when self window is frontmost (got {target_pid})"
                );
            },
            |_, _, _, _, _, _| {},
        );
        assert_eq!(res_self_front, (Some("Unbezel".to_owned()), false));
        assert_eq!(ax_calls, 0);

        // 2. No NSWorkspace hint yet, Unbezel elevated overlay sits over a fullscreen app ->
        // skips overlay and probes only the underlying external PID.
        let mut probed = Vec::new();
        let res_overlay = resolve_mac_foreground_state(
            self_pid,
            None,
            || displays.clone(),
            || {
                vec![
                    CgWindowSample {
                        owner_pid: self_pid,
                        owner_name: "Unbezel".to_owned(),
                        layer: 25,
                        alpha: 1.0,
                        bounds: (0.0, 0.0, 1728.0, 1117.0),
                    },
                    CgWindowSample {
                        owner_pid: 830,
                        owner_name: "IINA".to_owned(),
                        layer: 0,
                        alpha: 1.0,
                        bounds: (0.0, 0.0, 1728.0, 1117.0),
                    },
                ]
            },
            |target_pid, name| {
                assert_ne!(target_pid, self_pid);
                probed.push(target_pid);
                (
                    AxForegroundProbe {
                        pid: Some(target_pid),
                        app_name: name,
                        windows: vec![AxWindowProbe {
                            bounds: Some((0.0, 0.0, 1728.0, 1117.0)),
                            ax_fullscreen: AxFullScreenAttr::Unsupported,
                            has_close_button: Some(false),
                        }],
                    },
                    None,
                )
            },
            |_, _, _, _, _, _| {},
        );
        assert_eq!(res_overlay, (Some("IINA".to_owned()), true));
        assert_eq!(probed, vec![830]);
    }

    static TEST_OBSERVER_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    #[test]
    fn frontmost_callback_updates_cache_safely_and_wakes_waiter_immediately() {
        let _serial = TEST_OBSERVER_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .expect("lock test observer state");

        let state = global_frontmost_state();
        let saved_frontmost = state.0.lock().ok().and_then(|g| g.frontmost.clone());
        let saved_updated_at = state.0.lock().ok().and_then(|g| g.updated_at);
        let saved_refresh_at = state.0.lock().ok().and_then(|g| g.last_refresh_request_at);
        if let Ok(mut g) = state.0.lock() {
            g.clear_cache_only();
        }
        let start_wake_seq = state.0.lock().expect("lock state").wake_seq;

        let waiter_state = Arc::clone(state);
        let waiter = thread::spawn(move || {
            let guard = waiter_state.0.lock().expect("lock state");
            if guard.wake_seq == start_wake_seq {
                let (guard, timeout) = waiter_state
                    .1
                    .wait_timeout(guard, Duration::from_secs(2))
                    .expect("wait state");
                assert!(!timeout.timed_out(), "callback must wake poller promptly");
                guard.wake_seq
            } else {
                guard.wake_seq
            }
        });

        let self_pid = i32::try_from(std::process::id()).expect("valid pid");
        let name_c = CString::new("Unbezel").expect("cstr");
        // SAFETY: Valid NUL-terminated UTF-8 string and invalid/null edge inputs.
        unsafe {
            on_mac_frontmost_app_changed(-5, ptr::null(), false, false);
            on_mac_frontmost_app_changed(self_pid, name_c.as_ptr(), false, false);
        }
        assert_eq!(
            state.0.lock().expect("lock state").frontmost,
            Some(FrontmostAppHint {
                pid: self_pid,
                app_name: Some("Unbezel".to_owned()),
            })
        );
        let woken_seq = waiter.join().expect("waiter joined");
        assert!(woken_seq > start_wake_seq);

        if let Ok(mut g) = state.0.lock() {
            g.frontmost = saved_frontmost;
            g.updated_at = saved_updated_at;
            g.last_refresh_request_at = saved_refresh_at;
        }
    }

    #[test]
    fn frontmost_callback_handles_clear_dedup_invalid_utf8_and_observer_lifecycle() {
        let _serial = TEST_OBSERVER_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .expect("lock test observer state");

        let state = global_frontmost_state();
        let saved_frontmost = state.0.lock().ok().and_then(|g| g.frontmost.clone());
        let saved_updated_at = state.0.lock().ok().and_then(|g| g.updated_at);
        let saved_refresh_at = state.0.lock().ok().and_then(|g| g.last_refresh_request_at);
        let self_pid = i32::try_from(std::process::id()).expect("valid pid");
        let name_c = CString::new("Unbezel").expect("cstr");
        // SAFETY: Valid NUL-terminated UTF-8 string.
        unsafe {
            on_mac_frontmost_app_changed(self_pid, name_c.as_ptr(), false, false);
        }

        // `pid == 0` explicitly clears a previously cached PID and advances `change_seq`/`wake_seq`.
        let (change_before_clear, wake_before_clear) = {
            let g = state.0.lock().expect("lock state");
            (g.change_seq, g.wake_seq)
        };
        // SAFETY: Explicit clear signal (`pid == 0`, NULL name).
        unsafe {
            on_mac_frontmost_app_changed(0, ptr::null(), false, false);
        }
        {
            let g = state.0.lock().expect("lock state");
            assert_eq!(g.frontmost, None);
            assert!(g.updated_at.is_some());
            assert_eq!(g.change_seq, change_before_clear + 1);
            assert_eq!(g.wake_seq, wake_before_clear + 1);
        }

        // Consecutive unchanged `pid == 0` refresh callbacks do NOT advance `change_seq` or `wake_seq`.
        let (change_after_clear, wake_after_clear) = {
            let g = state.0.lock().expect("lock state");
            (g.change_seq, g.wake_seq)
        };
        // SAFETY: Repeated negative refresh response.
        unsafe {
            on_mac_frontmost_app_changed(0, ptr::null(), false, false);
        }
        {
            let g = state.0.lock().expect("lock state");
            assert_eq!(g.frontmost, None);
            assert_eq!(g.change_seq, change_after_clear);
            assert_eq!(g.wake_seq, wake_after_clear);
        }

        // Null name and invalid UTF-8 bytes are handled gracefully without panicking.
        let bad_utf8: [u8; 3] = [0xFF, 0xFE, 0x00];
        // SAFETY: Null pointer and NUL-terminated invalid UTF-8 byte sequence.
        unsafe {
            on_mac_frontmost_app_changed(4242, ptr::null(), false, false);
            assert_eq!(
                state.0.lock().expect("lock state").frontmost,
                Some(FrontmostAppHint {
                    pid: 4242,
                    app_name: None,
                })
            );
            on_mac_frontmost_app_changed(4243, bad_utf8.as_ptr().cast::<c_char>(), false, false);
            assert_eq!(
                state.0.lock().expect("lock state").frontmost,
                Some(FrontmostAppHint {
                    pid: 4243,
                    app_name: None,
                })
            );
            // `force_wake = true` on unchanged frontmost app advances `wake_seq` but NOT `change_seq`.
            let (c_before, w_before) = {
                let g = state.0.lock().expect("lock state");
                (g.change_seq, g.wake_seq)
            };
            on_mac_frontmost_app_changed(4243, ptr::null(), true, false);
            let g = state.0.lock().expect("lock state");
            assert_eq!(g.change_seq, c_before);
            assert_eq!(g.wake_seq, w_before + 1);
        }

        // Verify observer FFI start/refresh/stop lifecycle does not panic or deadlock.
        // SAFETY: Valid Rust C callback and generations returned by `unbezel_mac_fg_observer_start`.
        unsafe {
            let gen1 = unbezel_mac_fg_observer_start(on_mac_frontmost_app_changed);
            let gen2 = unbezel_mac_fg_observer_start(on_mac_frontmost_app_changed);
            assert!(gen1 > 0 && gen2 > gen1);
            unbezel_mac_fg_observer_request_refresh(gen2);
            unbezel_mac_fg_observer_request_refresh(gen2);
            unbezel_mac_fg_observer_stop(gen1);
            unbezel_mac_fg_observer_stop(gen2);
        }

        if let Ok(mut g) = state.0.lock() {
            g.frontmost = saved_frontmost;
            g.updated_at = saved_updated_at;
            g.last_refresh_request_at = saved_refresh_at;
        }
    }

    #[test]
    fn frontmost_cache_requests_throttled_refresh_and_expires_when_notifications_stall() {
        let base = Instant::now();
        let hint = FrontmostAppHint {
            pid: 999,
            app_name: Some("Unbezel".to_owned()),
        };
        let mut sync_state = FrontmostSyncState::default();
        assert!(sync_state.publish_observation(Some(hint.clone()), base, false));

        // 1. Fresh entry -> valid, no refresh requested.
        let (_, sampled, req) = sync_state.begin_sample_at(
            base + Duration::from_millis(500),
            FRONTMOST_HINT_REFRESH_AGE,
            FRONTMOST_HINT_TTL,
        );
        assert_eq!(sampled, Some(hint.clone()));
        assert!(!req);

        // 2. Aging entry (>= refresh age, <= TTL) -> still valid, requests one refresh, then
        // throttles subsequent samples during the cooldown window.
        let (_, sampled, req1) = sync_state.begin_sample_at(
            base + FRONTMOST_HINT_REFRESH_AGE,
            FRONTMOST_HINT_REFRESH_AGE,
            FRONTMOST_HINT_TTL,
        );
        assert_eq!(sampled, Some(hint.clone()));
        assert!(req1);

        let (_, sampled, req2) = sync_state.begin_sample_at(
            base + FRONTMOST_HINT_REFRESH_AGE + Duration::from_millis(200),
            FRONTMOST_HINT_REFRESH_AGE,
            FRONTMOST_HINT_TTL,
        );
        assert_eq!(sampled, Some(hint));
        assert!(!req2, "refresh requests must be throttled");

        // 3. Stale entry (> TTL, e.g. missing notifications or inactive RunLoop) -> expires to
        // `None` so polling falls back to CoreGraphics window Z-order instead of sticking forever.
        let (_, sampled, req3) = sync_state.begin_sample_at(
            base + FRONTMOST_HINT_TTL + Duration::from_millis(1),
            FRONTMOST_HINT_REFRESH_AGE,
            FRONTMOST_HINT_TTL,
        );
        assert_eq!(sampled, None);
        assert!(req3);
    }

    #[test]
    fn consecutive_nil_refreshes_do_not_starve_cg_fallback_dispatch() {
        let (tx, rx) = sync_channel(4);
        let tracker = Arc::new(HookLatencyTracker::new());
        let dispatcher = HookDispatcher::new(tx, tracker);
        let state: SharedFrontmostState =
            Arc::new((Mutex::new(FrontmostSyncState::default()), Condvar::new()));
        let base = Instant::now();

        // Simulate a prior `nil` observation establishing empty cache + negative refresh timestamp.
        publish_frontmost_observation(&state, None, base, false);

        let mut last_app = None;
        let mut last_fullscreen = false;
        let mut refresh_requests = 0usize;

        // Even if a refresh fires mid-sample and returns `nil` again (unchanged `None -> None`),
        // `change_seq` must NOT advance and the CG fallback fullscreen result must dispatch cleanly.
        let outcome1 = poll_step_with_stale_check(
            &dispatcher,
            &state,
            &mut last_app,
            &mut last_fullscreen,
            base + FRONTMOST_HINT_REFRESH_AGE,
            || {
                refresh_requests += 1;
            },
            |hint| {
                assert_eq!(hint, None);
                // Main queue delivers another `nil` response while CG fallback sampling is running.
                publish_frontmost_observation(
                    &state,
                    None,
                    base + FRONTMOST_HINT_REFRESH_AGE + Duration::from_millis(5),
                    false,
                );
                Some((Some("IINA".to_owned()), true))
            },
        );
        assert_eq!(outcome1, PollStepOutcome::Dispatched);
        assert_eq!(refresh_requests, 1);
        assert_eq!(
            rx.try_recv().ok(),
            Some(PlatformEvent::ForegroundApp {
                app_name: Some("IINA".to_owned()),
                fullscreen: true,
            })
        );

        // Next sample 200ms later must NOT spam another refresh request while within cooldown.
        let outcome2 = poll_step_with_stale_check(
            &dispatcher,
            &state,
            &mut last_app,
            &mut last_fullscreen,
            base + FRONTMOST_HINT_REFRESH_AGE + FOREGROUND_POLL_INTERVAL,
            || {
                refresh_requests += 1;
            },
            |hint| {
                assert_eq!(hint, None);
                Some((Some("IINA".to_owned()), true))
            },
        );
        assert_eq!(outcome2, PollStepOutcome::Unchanged);
        assert_eq!(refresh_requests, 1);
    }

    #[test]
    fn poll_step_discards_stale_external_fullscreen_when_frontmost_switches_mid_query() {
        use std::sync::Barrier;

        let (tx, rx) = sync_channel(4);
        let tracker = Arc::new(HookLatencyTracker::new());
        let dispatcher = HookDispatcher::new(tx, tracker);
        let state: SharedFrontmostState =
            Arc::new((Mutex::new(FrontmostSyncState::default()), Condvar::new()));
        let base = Instant::now();
        publish_frontmost_observation(
            &state,
            Some(FrontmostAppHint {
                pid: 4200,
                app_name: Some("Google Chrome".to_owned()),
            }),
            base,
            false,
        );

        let entered_query = Arc::new(Barrier::new(2));
        let switched_frontmost = Arc::new(Barrier::new(2));
        let state_bg = Arc::clone(&state);
        let entered_bg = Arc::clone(&entered_query);
        let switched_bg = Arc::clone(&switched_frontmost);
        let switcher = thread::spawn(move || {
            // Wait until the poller thread is mid-flight inside the slow external AX query.
            entered_bg.wait();
            publish_frontmost_observation(
                &state_bg,
                Some(FrontmostAppHint {
                    pid: 999,
                    app_name: Some("Unbezel".to_owned()),
                }),
                base + Duration::from_millis(20),
                false,
            );
            switched_bg.wait();
        });

        let mut last_app = None;
        let mut last_fullscreen = false;
        let outcome = poll_step_with_stale_check(
            &dispatcher,
            &state,
            &mut last_app,
            &mut last_fullscreen,
            base + Duration::from_millis(10),
            || {},
            |hint| {
                assert_eq!(hint.as_ref().map(|h| h.pid), Some(4200));
                entered_query.wait();
                switched_frontmost.wait();
                // Slow external AX query completes after user already switched back to Unbezel.
                Some((Some("Google Chrome".to_owned()), true))
            },
        );
        switcher.join().expect("switcher finished");

        assert_eq!(outcome, PollStepOutcome::StaleRetry);
        assert!(
            rx.try_recv().is_err(),
            "stale fullscreen event from before app switch must never be dispatched"
        );
        assert_eq!(last_app, None);
        assert!(!last_fullscreen);

        // Next immediate re-sample sees the new frontmost state (Unbezel, not fullscreen) and
        // dispatches cleanly.
        let outcome2 = poll_step_with_stale_check(
            &dispatcher,
            &state,
            &mut last_app,
            &mut last_fullscreen,
            base + Duration::from_millis(25),
            || {},
            |hint| {
                assert_eq!(hint.as_ref().map(|h| h.pid), Some(999));
                Some((Some("Unbezel".to_owned()), false))
            },
        );
        assert_eq!(outcome2, PollStepOutcome::Dispatched);
        assert_eq!(
            rx.try_recv().ok(),
            Some(PlatformEvent::ForegroundApp {
                app_name: Some("Unbezel".to_owned()),
                fullscreen: false,
            })
        );
    }

    #[test]
    fn final_validation_and_dispatch_serialize_atomically_under_single_lock() {
        let (tx, rx) = sync_channel(4);
        let tracker = Arc::new(HookLatencyTracker::new());
        let dispatcher = HookDispatcher::new(tx, tracker);
        let state: SharedFrontmostState =
            Arc::new((Mutex::new(FrontmostSyncState::default()), Condvar::new()));
        let base = Instant::now();
        publish_frontmost_observation(
            &state,
            Some(FrontmostAppHint {
                pid: 4200,
                app_name: Some("Google Chrome".to_owned()),
            }),
            base,
            false,
        );

        // Stress concurrent publication right as `poll_step_with_stale_check` finishes `query`:
        // either publication happens before the final lock (causing `StaleRetry`, 0 Chrome events)
        // OR after the atomic validation+dispatch lock (in which case a Chrome event is immediately
        // followed by a fresh `Unbezel` event on the next step — never an out-of-order reversal).
        for i in 0..64u64 {
            let mut last_app = None;
            let mut last_fullscreen = false;
            publish_frontmost_observation(
                &state,
                Some(FrontmostAppHint {
                    pid: 4200,
                    app_name: Some("Google Chrome".to_owned()),
                }),
                base + Duration::from_millis(i * 2),
                false,
            );

            let state_bg = Arc::clone(&state);
            let ts = base + Duration::from_millis(i * 2 + 1);
            let outcome = thread::scope(|scope| {
                let handle = scope.spawn(move || {
                    publish_frontmost_observation(
                        &state_bg,
                        Some(FrontmostAppHint {
                            pid: 999,
                            app_name: Some("Unbezel".to_owned()),
                        }),
                        ts,
                        false,
                    );
                });
                let out = poll_step_with_stale_check(
                    &dispatcher,
                    &state,
                    &mut last_app,
                    &mut last_fullscreen,
                    ts,
                    || {},
                    |hint| match hint {
                        Some(h) if h.pid == 999 => Some((Some("Unbezel".to_owned()), false)),
                        _ => Some((Some("Google Chrome".to_owned()), true)),
                    },
                );
                handle.join().expect("publisher joined");
                out
            });

            if outcome == PollStepOutcome::StaleRetry {
                assert!(
                    rx.try_recv().is_err(),
                    "StaleRetry must never leave an obsolete event in the channel"
                );
            } else {
                // Drain whatever event was legitimately committed before the switch.
                let _ = rx.try_recv();
            }

            // Re-sampling after the switch must always converge to `(Some("Unbezel"), false)`.
            let final_out = poll_step_with_stale_check(
                &dispatcher,
                &state,
                &mut last_app,
                &mut last_fullscreen,
                ts + Duration::from_millis(1),
                || {},
                |hint| {
                    assert_eq!(hint.as_ref().map(|h| h.pid), Some(999));
                    Some((Some("Unbezel".to_owned()), false))
                },
            );
            assert!(matches!(
                final_out,
                PollStepOutcome::Dispatched | PollStepOutcome::Unchanged
            ));
            assert_eq!(last_app.as_deref(), Some("Unbezel"));
            assert!(!last_fullscreen);
            while rx.try_recv().is_ok() {}
        }
    }

    #[test]
    fn external_ax_element_rejects_actual_process_id_and_unverified_child_handles() {
        let actual_pid = i32::try_from(std::process::id()).expect("valid current pid");
        let wrong_self_pid = actual_pid.saturating_add(1);
        assert!(
            ExternalAxElement::for_external_app(actual_pid, wrong_self_pid).is_none(),
            "for_external_app must double-check std::process::id() and refuse own PID"
        );

        // Child handle verifier must reject NULL and non-AXUIElement CF objects (e.g. CFString).
        assert!(!external_ax::verify_child_handle_for_test(
            ptr::null(),
            actual_pid
        ));
        let non_ax = cf_string_from_str("not-an-ax-element").expect("CFString");
        assert!(!external_ax::verify_child_handle_for_test(
            non_ax.as_ptr(),
            actual_pid
        ));

        // Using a benign external PID (`1`, launchd), verify `is_verified_external_ax_handle`
        // accepts valid external AX handles and rejects them when their PID matches `self_pid`.
        if let Some(ext) = ExternalAxElement::for_external_app(1, actual_pid) {
            assert!(external_ax::verify_child_handle_for_test(
                ext.raw_ptr_for_test(),
                actual_pid
            ));
            assert!(!external_ax::verify_child_handle_for_test(
                ext.raw_ptr_for_test(),
                1
            ));
        }
    }

    #[test]
    fn query_mac_foreground_state_executes_cleanly_without_panicking() {
        let _serial = TEST_OBSERVER_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .expect("lock test observer state");
        let _pool = AutoreleasePool::push();
        let (_app, _fs) = query_mac_foreground_state();

        // Repeatedly polling while `FRONTMOST_STATE` reports `self_pid` from a background thread
        // must always return `(Some("Unbezel"), false)` cleanly with zero AX self-queries.
        let state = global_frontmost_state();
        let saved_frontmost = state.0.lock().ok().and_then(|g| g.frontmost.clone());
        let saved_updated_at = state.0.lock().ok().and_then(|g| g.updated_at);
        let self_pid = i32::try_from(std::process::id()).expect("valid pid");
        publish_frontmost_observation(
            state,
            Some(FrontmostAppHint {
                pid: self_pid,
                app_name: Some("Unbezel".to_owned()),
            }),
            Instant::now(),
            false,
        );
        let bg = thread::Builder::new()
            .name("unbezel-mac-fg-test".to_owned())
            .spawn(|| {
                for _ in 0..200 {
                    let _pool = AutoreleasePool::push();
                    assert_eq!(
                        query_mac_foreground_state(),
                        (Some("Unbezel".to_owned()), false)
                    );
                }
            })
            .expect("spawn bg poller test");
        bg.join().expect("bg poller test finished cleanly");
        if let Ok(mut g) = state.0.lock() {
            g.frontmost = saved_frontmost;
            g.updated_at = saved_updated_at;
        }
    }
}
