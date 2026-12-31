//! macOS Dock unread-badge watcher via Accessibility (`AXUIElement` on `com.apple.dock`).
//!
//! Privacy invariants:
//! - Strictly metadata-only: reads ONLY Dock tile `AXSubrole`, `AXStatusLabel`, `AXTitle`, and
//!   `AXURL` (resolved to `CFBundleIdentifier` via `CFBundleCopyInfoDictionaryForURL`).
//! - NEVER requires Full Disk Access, NEVER opens `NotificationCenter` SQLite databases, and NEVER
//!   inspects notification banners or chat window contents.
//! - Uses pure `CoreFoundation` + `ApplicationServices` + `libproc` C APIs (no `AppKit` main-thread
//!   requirement, no variadic `objc_msgSend`), drains an `AutoreleasePool` every poll cycle, wraps
//!   every owned `CFTypeRef` in RAII `OwnedCf`, and guards poll + callback execution with
//!   `catch_unwind`.

#![allow(unsafe_code)]

use std::{
    collections::HashMap,
    ffi::{CStr, c_char, c_void},
    ptr,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use crate::{
    app_alert::{
        AppAlertCallback, AppAlertWatcherConfig, AppBadgeSample, BadgeDiffTracker,
        fallback_mac_app_id,
    },
    error::PlatformError,
};

type CFTypeRef = *const c_void;
type CFTypeID = usize;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFURLRef = *const c_void;
type CFNumberRef = *const c_void;
type CFBundleRef = *const c_void;
type AXUIElementRef = *const c_void;
type AXError = i32;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

const K_AX_ERROR_SUCCESS: AXError = 0;
const K_AX_ERROR_FAILURE: AXError = -25200;
const K_AX_ERROR_INVALID_UI_ELEMENT: AXError = -25202;
const K_AX_ERROR_CANNOT_COMPLETE: AXError = -25204;

const PROC_UID_ONLY: u32 = 4;
const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;
const DOCK_EXECUTABLE_PATH: &str = "/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock";
const BUNDLE_CACHE_MAX_ENTRIES: usize = 256;
const AX_MESSAGING_TIMEOUT_SECS: f32 = 1.0;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBundleIdentifierKey: CFStringRef;

    fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    fn CFRelease(cf: CFTypeRef);

    fn CFArrayGetTypeID() -> CFTypeID;
    fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> *const c_void;

    fn CFDictionaryGetTypeID() -> CFTypeID;
    fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;

    fn CFStringGetTypeID() -> CFTypeID;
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

    fn CFURLGetTypeID() -> CFTypeID;
    fn CFURLGetString(an_url: CFURLRef) -> CFStringRef;

    fn CFNumberGetTypeID() -> CFTypeID;
    fn CFNumberGetValue(number: CFNumberRef, the_type: isize, value_ptr: *mut c_void) -> u8;

    fn CFBundleGetMainBundle() -> CFBundleRef;
    fn CFBundleGetIdentifier(bundle: CFBundleRef) -> CFStringRef;
    fn CFBundleCopyInfoDictionaryForURL(url: CFURLRef) -> CFDictionaryRef;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32) -> AXError;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

unsafe extern "C" {
    fn getuid() -> u32;
    fn proc_listpids(r#type: u32, typeinfo: u32, buffer: *mut c_void, buffersize: i32) -> i32;
    fn proc_pidpath(pid: i32, buffer: *mut c_void, buffersize: u32) -> i32;
}

/// RAII CoreFoundation ownership guard ensuring deterministic `CFRelease` on every exit path.
struct OwnedCf(CFTypeRef);

impl OwnedCf {
    fn new(ptr: CFTypeRef) -> Option<Self> {
        if ptr.is_null() { None } else { Some(Self(ptr)) }
    }

    const fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for OwnedCf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was created/retained by CoreFoundation or ApplicationServices and
            // is owned exclusively by this guard.
            unsafe {
                CFRelease(self.0);
            }
            self.0 = ptr::null();
        }
    }
}

/// Scoped Objective-C/CoreFoundation autorelease pool for background polling ticks.
struct AutoreleasePool(*mut c_void);

impl AutoreleasePool {
    fn push() -> Self {
        // SAFETY: Paired with `objc_autoreleasePoolPop` on the same thread in `Drop`.
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        // SAFETY: Pops the autorelease pool created by `Self::push` on this thread.
        unsafe {
            objc_autoreleasePoolPop(self.0);
        }
    }
}

/// Pre-allocated `CFString` keys reused across Dock Accessibility polls (zero per-poll allocation).
struct DockAxAttrs {
    children: OwnedCf,
    role: OwnedCf,
    subrole: OwnedCf,
    title: OwnedCf,
    url: OwnedCf,
    status_label: OwnedCf,
}

impl DockAxAttrs {
    fn new() -> Option<Self> {
        Some(Self {
            children: create_cf_string(c"AXChildren")?,
            role: create_cf_string(c"AXRole")?,
            subrole: create_cf_string(c"AXSubrole")?,
            title: create_cf_string(c"AXTitle")?,
            url: create_cf_string(c"AXURL")?,
            status_label: create_cf_string(c"AXStatusLabel")?,
        })
    }
}

fn create_cf_string(cstr: &CStr) -> Option<OwnedCf> {
    // SAFETY: `cstr` is a valid NUL-terminated UTF-8 C string; result follows CF Create Rule.
    let ptr =
        unsafe { CFStringCreateWithCString(ptr::null(), cstr.as_ptr(), K_CF_STRING_ENCODING_UTF8) };
    OwnedCf::new(ptr)
}

/// Converts a borrowed `CFStringRef` into an owned Rust `String`.
unsafe fn cf_string_to_rust(cf_str: CFStringRef) -> Option<String> {
    if cf_str.is_null() {
        return None;
    }
    // SAFETY: Caller passes a valid `CFTypeRef`; type-checked via `CFGetTypeID`.
    unsafe {
        if CFGetTypeID(cf_str) != CFStringGetTypeID() {
            return None;
        }
        let len = CFStringGetLength(cf_str);
        if len <= 0 {
            return Some(String::new());
        }
        let max_bytes = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8);
        if max_bytes <= 0 {
            return None;
        }
        let buf_len = (max_bytes as usize).saturating_add(1);
        let mut buf = vec![0u8; buf_len];
        let ok = CFStringGetCString(
            cf_str,
            buf.as_mut_ptr().cast::<c_char>(),
            buf_len.cast_signed(),
            K_CF_STRING_ENCODING_UTF8,
        );
        if ok == 0 {
            return None;
        }
        let cstr = CStr::from_ptr(buf.as_ptr().cast::<c_char>());
        Some(cstr.to_string_lossy().into_owned())
    }
}

/// Converts a borrowed `AXStatusLabel` value (`CFStringRef` or `CFNumberRef`) into a Rust `String`.
unsafe fn cf_badge_value_to_rust(cf_val: CFTypeRef) -> Option<String> {
    if cf_val.is_null() {
        return None;
    }
    // SAFETY: Caller passes a valid `CFTypeRef`; type-checked via `CFGetTypeID`.
    unsafe {
        let tid = CFGetTypeID(cf_val);
        if tid == CFStringGetTypeID() {
            return cf_string_to_rust(cf_val);
        }
        if tid == CFNumberGetTypeID() {
            let mut n: i64 = 0;
            let ok = CFNumberGetValue(
                cf_val,
                K_CF_NUMBER_SINT64_TYPE,
                (&raw mut n).cast::<c_void>(),
            );
            if ok != 0 {
                return Some(n.to_string());
            }
        }
        None
    }
}

/// Returns the current process's macOS `CFBundleIdentifier`, if running inside a `.app` bundle.
fn current_bundle_identifier() -> Option<String> {
    // SAFETY: `CFBundleGetMainBundle` and `CFBundleGetIdentifier` return borrowed references.
    unsafe {
        let main_bundle = CFBundleGetMainBundle();
        if main_bundle.is_null() {
            return None;
        }
        let cf_id = CFBundleGetIdentifier(main_bundle);
        cf_string_to_rust(cf_id).filter(|s| !s.is_empty())
    }
}

/// Finds the PID of the current user's `/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock`.
pub(crate) fn find_dock_pid() -> Option<i32> {
    // SAFETY: Standard macOS `libproc` read-only queries scoped to the current UID.
    unsafe {
        let uid = getuid();
        let bytes_needed = proc_listpids(PROC_UID_ONLY, uid, ptr::null_mut(), 0);
        if bytes_needed <= 0 {
            return None;
        }
        let capacity = (bytes_needed as usize / std::mem::size_of::<i32>()).saturating_add(64);
        let mut pids = vec![0i32; capacity];
        let buf_bytes = i32::try_from(pids.len().saturating_mul(std::mem::size_of::<i32>()))
            .unwrap_or(i32::MAX);
        let bytes_written = proc_listpids(
            PROC_UID_ONLY,
            uid,
            pids.as_mut_ptr().cast::<c_void>(),
            buf_bytes,
        );
        if bytes_written <= 0 {
            return None;
        }
        let count = (bytes_written as usize / std::mem::size_of::<i32>()).min(pids.len());
        let mut path_buf = [0u8; PROC_PIDPATHINFO_MAXSIZE];

        for &pid in &pids[..count] {
            if pid <= 0 {
                continue;
            }
            let path_len = proc_pidpath(
                pid,
                path_buf.as_mut_ptr().cast::<c_void>(),
                path_buf.len() as u32,
            );
            if path_len <= 0 {
                continue;
            }
            let slice = &path_buf[..(path_len as usize).min(path_buf.len())];
            if slice == DOCK_EXECUTABLE_PATH.as_bytes() {
                return Some(pid);
            }
        }
        None
    }
}

/// Copies an Accessibility attribute from `element`, returning `(AXError, Option<OwnedCf>)`.
unsafe fn copy_ax_attr(element: AXUIElementRef, attr: &OwnedCf) -> (AXError, Option<OwnedCf>) {
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: Caller passes valid `AXUIElementRef` and `CFStringRef`; returned ref is owned.
    let err = unsafe { AXUIElementCopyAttributeValue(element, attr.as_ptr(), &raw mut out) };
    if err == K_AX_ERROR_SUCCESS {
        (err, OwnedCf::new(out))
    } else {
        // Defensive: never leak if a malformed implementation wrote a non-null pointer on error.
        let _ = OwnedCf::new(out);
        (err, None)
    }
}

unsafe fn copy_ax_string(element: AXUIElementRef, attr: &OwnedCf) -> Option<String> {
    // SAFETY: `copy_ax_attr` owns the returned CF object until `val` drops at function end.
    let (_, val) = unsafe { copy_ax_attr(element, attr) };
    let val = val?;
    unsafe { cf_string_to_rust(val.as_ptr()) }
}

/// Resolves an `AXApplicationDockItem`'s `AXURL` to `(bundle_id, url_string)` with bounded caching.
unsafe fn resolve_item_url_and_bundle_id(
    item: AXUIElementRef,
    attrs: &DockAxAttrs,
    bundle_id_cache: &mut HashMap<String, Option<String>>,
) -> (Option<String>, Option<String>) {
    // SAFETY: `copy_ax_attr` returns an owned `CFTypeRef` released when `url_cf` drops.
    let (_, Some(url_cf)) = (unsafe { copy_ax_attr(item, &attrs.url) }) else {
        return (None, None);
    };

    unsafe {
        let tid = CFGetTypeID(url_cf.as_ptr());
        if tid == CFStringGetTypeID() {
            let url_str = cf_string_to_rust(url_cf.as_ptr());
            return (None, url_str);
        }
        if tid != CFURLGetTypeID() {
            return (None, None);
        }

        // `CFURLGetString` returns a borrowed `CFStringRef` valid while `url_cf` lives.
        let url_str = cf_string_to_rust(CFURLGetString(url_cf.as_ptr()));
        if let Some(ref key) = url_str
            && let Some(cached) = bundle_id_cache.get(key)
        {
            return (cached.clone(), url_str);
        }

        // Read `Info.plist` dictionary without populating the global `CFBundle` cache.
        let bundle_id =
            OwnedCf::new(CFBundleCopyInfoDictionaryForURL(url_cf.as_ptr())).and_then(|info_dict| {
                if CFGetTypeID(info_dict.as_ptr()) != CFDictionaryGetTypeID() {
                    return None;
                }
                let raw_id = CFDictionaryGetValue(info_dict.as_ptr(), kCFBundleIdentifierKey);
                cf_string_to_rust(raw_id).filter(|s| !s.is_empty())
            });

        if let Some(ref key) = url_str {
            if bundle_id_cache.len() >= BUNDLE_CACHE_MAX_ENTRIES {
                bundle_id_cache.clear();
            }
            bundle_id_cache.insert(key.clone(), bundle_id.clone());
        }

        (bundle_id, url_str)
    }
}

/// Inspects one candidate `AXUIElementRef` inside Dock; pushes an [`AppBadgeSample`] if it is an
/// `AXApplicationDockItem` with a non-empty `AXStatusLabel`.
unsafe fn inspect_dock_item(
    item: AXUIElementRef,
    attrs: &DockAxAttrs,
    bundle_id_cache: &mut HashMap<String, Option<String>>,
    out: &mut Vec<AppBadgeSample>,
) {
    // SAFETY: Caller verified `item` is a valid non-null `AXUIElementRef`.
    unsafe {
        let Some(subrole) = copy_ax_string(item, &attrs.subrole) else {
            return;
        };
        if subrole != "AXApplicationDockItem" {
            return;
        }

        // Check `AXStatusLabel` FIRST so unbadged Dock icons incur zero `AXTitle`/`AXURL` IPC.
        let (_, Some(status_cf)) = copy_ax_attr(item, &attrs.status_label) else {
            return;
        };
        let Some(status_label) = cf_badge_value_to_rust(status_cf.as_ptr()) else {
            return;
        };
        if status_label.trim().is_empty() {
            return;
        }

        let title = copy_ax_string(item, &attrs.title).unwrap_or_default();
        let (bundle_id, url_str) = resolve_item_url_and_bundle_id(item, attrs, bundle_id_cache);
        let Some(app_id) = bundle_id.or_else(|| fallback_mac_app_id(url_str.as_deref(), &title))
        else {
            return;
        };
        let app_name = if title.trim().is_empty() {
            app_id.clone()
        } else {
            title
        };

        out.push(AppBadgeSample {
            app_id,
            app_name,
            status_label,
        });
    }
}

/// Polls `com.apple.dock` once via Accessibility.
///
/// Returns `None` when Accessibility permission is unavailable or Dock IPC fails (so the caller
/// preserves tracked state rather than spuriously dismissing every active alert).
fn poll_dock_badges(
    attrs: &DockAxAttrs,
    cached_dock_pid: &mut Option<i32>,
    bundle_id_cache: &mut HashMap<String, Option<String>>,
) -> Option<Vec<AppBadgeSample>> {
    // SAFETY: Pure CoreFoundation / ApplicationServices read-only Accessibility queries.
    unsafe {
        if !AXIsProcessTrusted() {
            return None;
        }

        let dock_pid = if let Some(pid) = *cached_dock_pid {
            pid
        } else {
            let pid = find_dock_pid()?;
            *cached_dock_pid = Some(pid);
            pid
        };

        let dock_app = OwnedCf::new(AXUIElementCreateApplication(dock_pid))?;
        let _ = AXUIElementSetMessagingTimeout(dock_app.as_ptr(), AX_MESSAGING_TIMEOUT_SECS);

        let (err, children_opt) = copy_ax_attr(dock_app.as_ptr(), &attrs.children);
        let Some(children_cf) = children_opt else {
            if matches!(
                err,
                K_AX_ERROR_INVALID_UI_ELEMENT | K_AX_ERROR_CANNOT_COMPLETE | K_AX_ERROR_FAILURE
            ) {
                *cached_dock_pid = None;
            }
            return None;
        };
        if CFGetTypeID(children_cf.as_ptr()) != CFArrayGetTypeID() {
            return None;
        }

        let ax_type_id = AXUIElementGetTypeID();
        let top_count = CFArrayGetCount(children_cf.as_ptr());
        let mut saw_dock_list = false;
        let mut samples = Vec::new();

        for i in 0..top_count {
            let child = CFArrayGetValueAtIndex(children_cf.as_ptr(), i);
            if child.is_null() || CFGetTypeID(child) != ax_type_id {
                continue;
            }
            let role = copy_ax_string(child, &attrs.role);
            if role.as_deref() == Some("AXList") {
                let (_, Some(list_children_cf)) = copy_ax_attr(child, &attrs.children) else {
                    continue;
                };
                if CFGetTypeID(list_children_cf.as_ptr()) != CFArrayGetTypeID() {
                    continue;
                }
                saw_dock_list = true;
                let item_count = CFArrayGetCount(list_children_cf.as_ptr());
                for j in 0..item_count {
                    let item = CFArrayGetValueAtIndex(list_children_cf.as_ptr(), j);
                    if item.is_null() || CFGetTypeID(item) != ax_type_id {
                        continue;
                    }
                    inspect_dock_item(item, attrs, bundle_id_cache, &mut samples);
                }
            } else if role.as_deref() == Some("AXDockItem") {
                saw_dock_list = true;
                inspect_dock_item(child, attrs, bundle_id_cache, &mut samples);
            }
        }

        if saw_dock_list { Some(samples) } else { None }
    }
}

/// Native macOS Dock Accessibility watcher managed by [`crate::app_alert::AppAlertWatcher`].
pub(crate) struct MacAppAlertWatcher {
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    running: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for MacAppAlertWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacAppAlertWatcher")
            .field("running", &self.is_running())
            .finish_non_exhaustive()
    }
}

impl MacAppAlertWatcher {
    pub(crate) fn start(
        config: AppAlertWatcherConfig,
        callback: AppAlertCallback,
    ) -> Result<Self, PlatformError> {
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let running = Arc::new(AtomicBool::new(true));
        let poll_interval = config.effective_poll_interval();
        let debounce_window = config.debounce_window;

        let thread_signal = Arc::clone(&stop_signal);
        let thread_running = Arc::clone(&running);

        let join = thread::Builder::new()
            .name("unbezel-app-alert-mac".to_owned())
            .spawn(move || {
                run_mac_poll_loop(
                    &thread_signal,
                    &thread_running,
                    poll_interval,
                    debounce_window,
                    &callback,
                );
            })
            .map_err(|e| {
                PlatformError::Os(format!("failed to spawn macOS app-alert thread: {e}"))
            })?;

        Ok(Self {
            stop_signal,
            running,
            join: Some(join),
        })
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub(crate) fn stop(&mut self) {
        {
            let mut stopped = self
                .stop_signal
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *stopped = true;
            self.stop_signal.1.notify_all();
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.running.store(false, Ordering::Release);
    }
}

impl Drop for MacAppAlertWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_mac_poll_loop(
    stop_signal: &(Mutex<bool>, Condvar),
    running: &AtomicBool,
    poll_interval: std::time::Duration,
    debounce_window: std::time::Duration,
    callback: &AppAlertCallback,
) {
    struct RunningReset<'a>(&'a AtomicBool);
    impl Drop for RunningReset<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let _reset = RunningReset(running);

    let Some(attrs) = DockAxAttrs::new() else {
        return;
    };

    let mut tracker = BadgeDiffTracker::new(debounce_window);
    if let Some(self_bid) = current_bundle_identifier() {
        tracker = tracker.with_self_app_id(self_bid);
    }

    let mut cached_dock_pid: Option<i32> = None;
    let mut bundle_id_cache: HashMap<String, Option<String>> = HashMap::new();

    loop {
        {
            let stopped = stop_signal.0.lock().unwrap_or_else(PoisonError::into_inner);
            if *stopped {
                break;
            }
        }

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _pool = AutoreleasePool::push();
            if let Some(samples) =
                poll_dock_badges(&attrs, &mut cached_dock_pid, &mut bundle_id_cache)
            {
                let events = tracker.apply_badge_snapshot(&samples, Instant::now());
                for event in events {
                    callback(event);
                }
            }
        }));

        let guard = stop_signal.0.lock().unwrap_or_else(PoisonError::into_inner);
        if *guard {
            break;
        }
        let (guard, _) = stop_signal
            .1
            .wait_timeout(guard, poll_interval)
            .unwrap_or_else(PoisonError::into_inner);
        if *guard {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_alert::{AppAlertWatcher, AppAlertWatcherConfig};
    use std::time::Duration;

    #[test]
    fn mac_watcher_starts_and_stops_promptly_without_blocking() {
        let config = AppAlertWatcherConfig {
            poll_interval: Duration::from_secs(5),
            debounce_window: Duration::from_secs(3),
        };
        let (mut watcher, _rx) = AppAlertWatcher::start_with_config(config)
            .expect("macOS app-alert watcher should start cleanly even without Accessibility");
        assert_eq!(watcher.backend_name(), "macos-dock-ax");
        assert!(watcher.is_running());

        let stop_start = Instant::now();
        watcher.stop();
        assert!(!watcher.is_running());
        assert!(
            stop_start.elapsed() < Duration::from_secs(2),
            "stop() should wake condvar immediately rather than waiting for full poll_interval"
        );
        // Second stop is a safe idempotent no-op.
        watcher.stop();
    }

    #[test]
    fn mac_cf_string_roundtrip_and_dock_pid_lookup() {
        let cf = create_cf_string(c"AXStatusLabel").expect("CFString creation should succeed");
        // SAFETY: `cf` holds a valid owned `CFStringRef`.
        let roundtrip = unsafe { cf_string_to_rust(cf.as_ptr()) };
        assert_eq!(roundtrip.as_deref(), Some("AXStatusLabel"));

        // Dock PID lookup must never panic (returns `Some(pid)` on interactive desktop sessions).
        let _ = find_dock_pid();
    }
}
