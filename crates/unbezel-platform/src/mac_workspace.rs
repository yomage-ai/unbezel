//! macOS native workspace primitives: display wake (`IOKit`), screen lock (`SACLockScreenImmediate`),
//! global shortcuts (Carbon `RegisterEventHotKey`), privacy curtain (`NSWindowSharingNone` +
//! `SCContentFilter` exclusion), and adaptive display profile negotiation (`CoreGraphics`).

#![allow(unsafe_code)]

use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_void},
    process::Command,
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
};

use crate::{
    display_profile::{DisplayModeInfo, MIN_SAFE_DISPLAY_HEIGHT, MIN_SAFE_DISPLAY_WIDTH},
    keymap_mac::keycode_to_mac_cgkeycode,
    privacy::{PrivacyEscapeCallback, ScreenPowerState, next_curtain_generation},
    shortcut::{
        GlobalShortcut, GlobalShortcutCallback, GlobalShortcutEvent, GlobalShortcutId,
        ShortcutModifiers, current_timestamp_ms,
    },
};

type CGDirectDisplayID = u32;
type CGDisplayModeRef = *const c_void;
type CGDisplayConfigRef = *mut c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFBooleanRef = *const c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_IOPM_USER_ACTIVE_LOCAL: u32 = 0;
const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
const K_CG_CONFIGURE_FOR_APP_ONLY: u32 = 0;
const RTLD_LAZY: i32 = 0x1;

const CARBON_CMD_KEY: u32 = 1 << 8;
const CARBON_SHIFT_KEY: u32 = 1 << 9;
const CARBON_OPTION_KEY: u32 = 1 << 11;
const CARBON_CONTROL_KEY: u32 = 1 << 12;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionDeclareUserActivity(
        assertion_name: CFStringRef,
        user_type: u32,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionCreateWithName(
        assertion_type: CFStringRef,
        assertion_level: u32,
        assertion_name: CFStringRef,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
    fn IOPSCopyPowerSourcesInfo() -> *const c_void;
    fn IOPSGetProvidingPowerSourceType(snapshot: *const c_void) -> CFStringRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFDictionaryRef;
    fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringCompare(s1: CFStringRef, s2: CFStringRef, opts: usize) -> isize;
    fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    static kCGDisplayShowDuplicateLowResolutionModes: CFStringRef;
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut CGDirectDisplayID,
        display_count: *mut u32,
    ) -> i32;
    fn CGDisplayIsAsleep(display: CGDirectDisplayID) -> u32;
    fn CGDisplayIsOnline(display: CGDirectDisplayID) -> u32;
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    fn CGDisplayCopyDisplayMode(display: CGDirectDisplayID) -> CGDisplayModeRef;
    fn CGDisplayCopyAllDisplayModes(
        display: CGDirectDisplayID,
        options: CFDictionaryRef,
    ) -> CFArrayRef;
    fn CGDisplayModeRetain(mode: CGDisplayModeRef) -> CGDisplayModeRef;
    fn CGDisplayModeRelease(mode: CGDisplayModeRef);
    fn CGDisplayModeGetWidth(mode: CGDisplayModeRef) -> usize;
    fn CGDisplayModeGetHeight(mode: CGDisplayModeRef) -> usize;
    fn CGDisplayModeGetPixelWidth(mode: CGDisplayModeRef) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: CGDisplayModeRef) -> usize;
    fn CGDisplayModeGetRefreshRate(mode: CGDisplayModeRef) -> f64;
    fn CGDisplayModeIsUsableForDesktopGUI(mode: CGDisplayModeRef) -> bool;
    fn CGBeginDisplayConfiguration(config: *mut CGDisplayConfigRef) -> i32;
    fn CGConfigureDisplayWithDisplayMode(
        config: CGDisplayConfigRef,
        display: CGDirectDisplayID,
        mode: CGDisplayModeRef,
        options: CFDictionaryRef,
    ) -> i32;
    fn CGCompleteDisplayConfiguration(config: CGDisplayConfigRef, option: u32) -> i32;
    fn CGCancelDisplayConfiguration(config: CGDisplayConfigRef) -> i32;
}

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flag: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> i32;

    fn unbezel_mac_privacy_curtain_enable(
        generation: u64,
        hint_utf8: *const c_char,
        escape_cb: Option<extern "C" fn(u64)>,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> i32;
    fn unbezel_mac_privacy_curtain_disable(generation: u64);

    fn unbezel_mac_register_hotkey(
        token: u32,
        keycode: u32,
        carbon_modifiers: u32,
        cb: Option<extern "C" fn(u32)>,
        out_ref: *mut *mut c_void,
    ) -> i32;
    fn unbezel_mac_unregister_hotkey(raw_ref: *mut c_void);

    fn unbezel_mac_begin_background_activity(reason_utf8: *const c_char) -> *mut c_void;
    fn unbezel_mac_end_background_activity(raw_token: *mut c_void);
}

// ============================================================================
// 1. Remote Display Wake (IOKit IOPMAssertionDeclareUserActivity)
// ============================================================================

static WAKE_ASSERTION_ID: AtomicU32 = AtomicU32::new(0);

pub(crate) fn is_display_asleep() -> bool {
    // SAFETY: Read-only CoreGraphics display power query.
    unsafe { CGDisplayIsAsleep(CGMainDisplayID()) != 0 }
}

pub(crate) fn wake_display_detailed() -> Result<crate::privacy::WakeDisplayOutcome, String> {
    wake_display().map(|()| crate::privacy::WakeDisplayOutcome::Woken)
}

pub(crate) fn wake_display() -> Result<(), String> {
    // SAFETY: Standard IOKit/CoreFoundation call using valid UTF-8 CFString and stack assertion ID.
    unsafe {
        let name = CFStringCreateWithCString(
            ptr::null(),
            c"Unbezel Remote Display Wake".as_ptr(),
            K_CF_STRING_ENCODING_UTF8,
        );
        if name.is_null() {
            return Err("CFStringCreateWithCString failed for display wake".to_owned());
        }
        let mut assertion_id = WAKE_ASSERTION_ID.load(Ordering::Acquire);
        let status =
            IOPMAssertionDeclareUserActivity(name, K_IOPM_USER_ACTIVE_LOCAL, &raw mut assertion_id);
        CFRelease(name);

        if status != 0 {
            return Err(format!(
                "IOPMAssertionDeclareUserActivity failed with IOReturn {status:#x}"
            ));
        }
        WAKE_ASSERTION_ID.store(assertion_id, Ordering::Release);

        // If the primary panel still reports asleep, pulse a zero-delta pointer event at the
        // current location (no keystrokes, no cursor jump).
        if CGDisplayIsAsleep(CGMainDisplayID()) != 0 {
            super::pulse_non_destructive_wake_pointer();
        }
        Ok(())
    }
}

/// Wakes the primary macOS display and waits up to `timeout` for `CGDisplayIsAsleep` to clear
/// so `ScreenCaptureKit` / `CGWindowListCreateImage` sees an active framebuffer immediately.
pub(crate) fn wake_display_and_wait(timeout: std::time::Duration) -> Result<(), String> {
    wake_display()?;
    if timeout.is_zero() {
        return Ok(());
    }
    let start = std::time::Instant::now();
    let mut repulsed = false;
    while start.elapsed() < timeout {
        // SAFETY: Read-only CoreGraphics display power query.
        let asleep = unsafe { CGDisplayIsAsleep(CGMainDisplayID()) != 0 };
        if !asleep {
            return Ok(());
        }
        if !repulsed && start.elapsed() >= std::time::Duration::from_millis(400) {
            repulsed = true;
            let _ = wake_display();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Ok(())
}

/// Returns `true` unless the Mac is currently running on internal laptop battery power
/// (`"Battery Power"`). Desktop Macs without batteries return `true`.
pub(crate) fn is_on_ac_power() -> bool {
    // SAFETY: Standard IOKit/CoreFoundation power-source query; releases `snapshot` and `battery_key`.
    unsafe {
        let snapshot = IOPSCopyPowerSourcesInfo();
        if snapshot.is_null() {
            return true;
        }
        let source_type = IOPSGetProvidingPowerSourceType(snapshot);
        let on_battery = if source_type.is_null() {
            false
        } else {
            let battery_key = CFStringCreateWithCString(
                ptr::null(),
                c"Battery Power".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if battery_key.is_null() {
                false
            } else {
                let cmp = CFStringCompare(source_type, battery_key, 0);
                CFRelease(battery_key);
                cmp == 0
            }
        };
        CFRelease(snapshot);
        !on_battery
    }
}

/// Queries live macOS primary display sleep and session lock state using thread-safe CoreGraphics APIs.
pub(crate) fn local_screen_state() -> ScreenPowerState {
    // SAFETY: Read-only CoreGraphics display/session state queries; releases returned CFDictionary.
    unsafe {
        let display_asleep = CGDisplayIsAsleep(CGMainDisplayID()) != 0;
        let mut screen_locked = false;
        let dict = CGSessionCopyCurrentDictionary();
        if !dict.is_null() {
            let lock_key = CFStringCreateWithCString(
                ptr::null(),
                c"CGSSessionScreenIsLocked".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if !lock_key.is_null() {
                let val = CFDictionaryGetValue(dict, lock_key);
                screen_locked = !val.is_null() && val == kCFBooleanTrue;
                CFRelease(lock_key);
            }
            CFRelease(dict);
        }
        ScreenPowerState {
            display_asleep,
            screen_locked,
        }
    }
}

/// RAII `IOKit` power assertion + Foundation App Nap prevention guard on macOS.
#[derive(Debug)]
pub(crate) struct MacPowerAssertion {
    assertion_id: u32,
    activity_token: usize,
}

impl MacPowerAssertion {
    fn create(assertion_type: &CStr, reason: &str) -> Result<Self, String> {
        let reason_c = CString::new(reason)
            .unwrap_or_else(|_| CString::new("Unbezel remote host keep-awake").expect("static cstr"));
        // SAFETY: Standard IOKit `IOPMAssertionCreateWithName` and ARC-bridged `NSProcessInfo`
        // activity token; both are released deterministically in `Drop`.
        unsafe {
            let type_cf =
                CFStringCreateWithCString(ptr::null(), assertion_type.as_ptr(), K_CF_STRING_ENCODING_UTF8);
            let name_cf =
                CFStringCreateWithCString(ptr::null(), reason_c.as_ptr(), K_CF_STRING_ENCODING_UTF8);
            if type_cf.is_null() || name_cf.is_null() {
                if !type_cf.is_null() {
                    CFRelease(type_cf);
                }
                if !name_cf.is_null() {
                    CFRelease(name_cf);
                }
                return Err("CFStringCreateWithCString failed for power assertion".to_owned());
            }
            let mut assertion_id = 0u32;
            let status = IOPMAssertionCreateWithName(
                type_cf,
                K_IOPM_ASSERTION_LEVEL_ON,
                name_cf,
                &raw mut assertion_id,
            );
            CFRelease(type_cf);
            CFRelease(name_cf);
            if status != 0 {
                return Err(format!(
                    "IOPMAssertionCreateWithName failed with IOReturn {status:#x}"
                ));
            }
            let activity_token = unbezel_mac_begin_background_activity(reason_c.as_ptr()) as usize;
            Ok(Self {
                assertion_id,
                activity_token,
            })
        }
    }

    /// Prevents whole-machine System Sleep while allowing the display to sleep normally.
    pub(crate) fn prevent_system_sleep(reason: &str) -> Result<Self, String> {
        Self::create(c"PreventUserIdleSystemSleep", reason)
    }

    /// Prevents both Display Sleep and System Sleep while a remote screen stream is active.
    pub(crate) fn prevent_display_sleep(reason: &str) -> Result<Self, String> {
        Self::create(c"PreventUserIdleDisplaySleep", reason)
    }
}

impl Drop for MacPowerAssertion {
    fn drop(&mut self) {
        // SAFETY: Releases the IOKit assertion ID and Foundation activity token owned by `self`.
        unsafe {
            if self.assertion_id != 0 {
                let _ = IOPMAssertionRelease(self.assertion_id);
                self.assertion_id = 0;
            }
            if self.activity_token != 0 {
                unbezel_mac_end_background_activity(self.activity_token as *mut c_void);
                self.activity_token = 0;
            }
        }
    }
}

// ============================================================================
// 2. Lock Screen (SACLockScreenImmediate + CGSession / pmset fallbacks)
// ============================================================================

pub(crate) fn lock_screen() -> Result<(), String> {
    // Primary: Apple's `SACLockScreenImmediate` in `login.framework` locks immediately without
    // requiring Accessibility or synthetic keyboard shortcuts.
    // SAFETY: Dynamic lookup of a zero-argument `extern "C" fn()` symbol from Apple's system framework.
    unsafe {
        let handle = dlopen(
            c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login".as_ptr(),
            RTLD_LAZY,
        );
        if !handle.is_null() {
            let sym = dlsym(handle, c"SACLockScreenImmediate".as_ptr());
            if !sym.is_null() {
                let lock_fn: extern "C" fn() = std::mem::transmute(sym);
                lock_fn();
                dlclose(handle);
                return Ok(());
            }
            dlclose(handle);
        }
    }

    let cgsession = "/System/Library/CoreServices/Menu Extras/User.menu/Contents/Resources/CGSession";
    if std::path::Path::new(cgsession).exists()
        && let Ok(status) = Command::new(cgsession).arg("-suspend").status()
        && status.success()
    {
        return Ok(());
    }

    let pmset = Command::new("/usr/bin/pmset")
        .arg("displaysleepnow")
        .status()
        .map_err(|e| format!("failed to invoke pmset displaysleepnow: {e}"))?;
    if pmset.success() {
        Ok(())
    } else {
        Err(format!("pmset displaysleepnow exited with {pmset}"))
    }
}

// ============================================================================
// 3. Global Shortcuts (Carbon RegisterEventHotKey)
// ============================================================================

struct HotkeyDispatchEntry {
    id: GlobalShortcutId,
    shortcut: GlobalShortcut,
    callback: GlobalShortcutCallback,
}

static NEXT_HOTKEY_TOKEN: AtomicU32 = AtomicU32::new(1);
static HOTKEY_DISPATCH_TABLE: OnceLock<Mutex<HashMap<u32, HotkeyDispatchEntry>>> = OnceLock::new();

fn hotkey_dispatch_table() -> &'static Mutex<HashMap<u32, HotkeyDispatchEntry>> {
    HOTKEY_DISPATCH_TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

extern "C" fn mac_hotkey_trampoline(token: u32) {
    let entry = {
        let table = hotkey_dispatch_table()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        table
            .get(&token)
            .map(|e| (e.id, e.shortcut, Arc::clone(&e.callback)))
    };
    if let Some((id, shortcut, cb)) = entry {
        cb(GlobalShortcutEvent {
            id,
            shortcut,
            timestamp_ms: current_timestamp_ms(),
        });
    }
}

fn modifiers_to_carbon(m: ShortcutModifiers) -> u32 {
    let mut out = 0u32;
    if m.meta {
        out |= CARBON_CMD_KEY;
    }
    if m.shift {
        out |= CARBON_SHIFT_KEY;
    }
    if m.alt {
        out |= CARBON_OPTION_KEY;
    }
    if m.ctrl {
        out |= CARBON_CONTROL_KEY;
    }
    out
}

struct HotkeyHandle {
    token: u32,
    raw_ref: *mut c_void,
}

// SAFETY: `EventHotKeyRef` is an opaque Carbon handle only passed back to `UnregisterEventHotKey`.
unsafe impl Send for HotkeyHandle {}

impl std::fmt::Debug for HotkeyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotkeyHandle")
            .field("token", &self.token)
            .finish_non_exhaustive()
    }
}

pub(crate) struct MacHotkeyBackend {
    callback: GlobalShortcutCallback,
    handles: HashMap<GlobalShortcutId, HotkeyHandle>,
}

impl std::fmt::Debug for MacHotkeyBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacHotkeyBackend")
            .field("registered_count", &self.handles.len())
            .finish_non_exhaustive()
    }
}

impl MacHotkeyBackend {
    pub(crate) fn new(callback: GlobalShortcutCallback) -> Self {
        Self {
            callback,
            handles: HashMap::new(),
        }
    }

    pub(crate) fn register(
        &mut self,
        id: GlobalShortcutId,
        shortcut: GlobalShortcut,
    ) -> Result<(), String> {
        let Some(cg_keycode) = keycode_to_mac_cgkeycode(shortcut.key) else {
            return Err(format!("key {:?} has no macOS CGKeyCode mapping", shortcut.key));
        };
        let carbon_mods = modifiers_to_carbon(shortcut.modifiers);
        let token = NEXT_HOTKEY_TOKEN.fetch_add(1, Ordering::Relaxed);

        {
            let mut table = hotkey_dispatch_table()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            table.insert(
                token,
                HotkeyDispatchEntry {
                    id,
                    shortcut,
                    callback: Arc::clone(&self.callback),
                },
            );
        }

        let mut raw_ref: *mut c_void = ptr::null_mut();
        // SAFETY: Valid output pointer and static extern "C" trampoline.
        let status = unsafe {
            unbezel_mac_register_hotkey(
                token,
                u32::from(cg_keycode),
                carbon_mods,
                Some(mac_hotkey_trampoline),
                &raw mut raw_ref,
            )
        };

        if status != 0 || raw_ref.is_null() {
            let mut table = hotkey_dispatch_table()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            table.remove(&token);
            if status == -1712 {
                return Err(
                    "macOS RegisterEventHotKey timed out waiting for main UI runloop (OSStatus -1712)"
                        .to_owned(),
                );
            }
            return Err(format!(
                "macOS RegisterEventHotKey rejected binding (OSStatus {status})"
            ));
        }

        self.handles.insert(id, HotkeyHandle { token, raw_ref });
        Ok(())
    }

    pub(crate) fn unregister(&mut self, id: GlobalShortcutId) {
        if let Some(handle) = self.handles.remove(&id) {
            {
                let mut table = hotkey_dispatch_table()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                table.remove(&handle.token);
            }
            // SAFETY: Handle came from `unbezel_mac_register_hotkey` and is unregistered once.
            unsafe {
                unbezel_mac_unregister_hotkey(handle.raw_ref);
            }
        }
    }

    pub(crate) fn unregister_all(&mut self) {
        let ids: Vec<GlobalShortcutId> = self.handles.keys().copied().collect();
        for id in ids {
            self.unregister(id);
        }
    }
}

impl Drop for MacHotkeyBackend {
    fn drop(&mut self) {
        self.unregister_all();
    }
}

// ============================================================================
// 4. Privacy Curtain (NSWindowSharingNone + SCContentFilter exclusion)
// ============================================================================

static CURTAIN_ESCAPE_HANDLERS: OnceLock<Mutex<HashMap<u64, PrivacyEscapeCallback>>> =
    OnceLock::new();

fn curtain_escape_handlers() -> &'static Mutex<HashMap<u64, PrivacyEscapeCallback>> {
    CURTAIN_ESCAPE_HANDLERS.get_or_init(|| Mutex::new(HashMap::new()))
}

extern "C" fn mac_curtain_escape_trampoline(generation: u64) {
    let cb = {
        let mut map = curtain_escape_handlers()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(&generation)
    };
    if let Some(handler) = cb {
        handler();
    }
}

#[derive(Debug)]
pub(crate) struct MacPrivacyCurtain {
    generation: u64,
    torn_down: bool,
}

impl MacPrivacyCurtain {
    pub(crate) fn enable(
        hint: &str,
        on_escape: PrivacyEscapeCallback,
    ) -> Result<Self, String> {
        let generation = next_curtain_generation();
        let c_hint = CString::new(hint)
            .unwrap_or_else(|_| CString::new("Unbezel Privacy Mode").expect("static ASCII"));
        {
            let mut map = curtain_escape_handlers()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(generation, on_escape);
        }

        let mut err_buf = [0 as c_char; 256];
        // SAFETY: Valid NUL-terminated UTF-8 string, valid error buffer, static C trampoline.
        let rc = unsafe {
            unbezel_mac_privacy_curtain_enable(
                generation,
                c_hint.as_ptr(),
                Some(mac_curtain_escape_trampoline),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != 0 {
            let mut map = curtain_escape_handlers()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.remove(&generation);
            // SAFETY: `unbezel_mac_privacy_curtain_enable` NUL-terminates `err_buf` on error.
            let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(if msg.is_empty() {
                format!("macOS privacy curtain enable failed (code {rc})")
            } else {
                msg
            });
        }

        Ok(Self {
            generation,
            torn_down: false,
        })
    }

    pub(crate) fn teardown(&mut self) {
        if self.torn_down {
            return;
        }
        self.torn_down = true;
        {
            let mut map = curtain_escape_handlers()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.remove(&self.generation);
        }
        // SAFETY: Idempotent main-queue window teardown guarded by generation.
        unsafe {
            unbezel_mac_privacy_curtain_disable(self.generation);
        }
    }
}

impl Drop for MacPrivacyCurtain {
    fn drop(&mut self) {
        self.teardown();
    }
}

// ============================================================================
// 5. Adaptive Display Profile Negotiation (CoreGraphics)
// ============================================================================

pub(crate) struct MacSavedDisplayMode {
    display_id: CGDirectDisplayID,
    mode_ref: CGDisplayModeRef,
}

// SAFETY: `CGDisplayModeRef` is an immutable retained CoreFoundation object safe to pass across
// threads and released exactly once on restore or drop.
unsafe impl Send for MacSavedDisplayMode {}
unsafe impl Sync for MacSavedDisplayMode {}

impl std::fmt::Debug for MacSavedDisplayMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacSavedDisplayMode")
            .field("display_id", &self.display_id)
            .finish_non_exhaustive()
    }
}

impl MacSavedDisplayMode {
    pub(crate) fn restore(&self) -> Result<(), String> {
        if self.mode_ref.is_null() {
            return Ok(());
        }
        apply_cg_display_mode(self.display_id, self.mode_ref)
    }
}

impl Drop for MacSavedDisplayMode {
    fn drop(&mut self) {
        if !self.mode_ref.is_null() {
            // SAFETY: Release owned retained `CGDisplayModeRef` exactly once on drop.
            unsafe {
                CGDisplayModeRelease(self.mode_ref);
            }
            self.mode_ref = ptr::null();
        }
    }
}

fn resolve_cg_display(display_id: u32) -> Result<CGDirectDisplayID, String> {
    // SAFETY: Read-only CoreGraphics active display enumeration.
    unsafe {
        let main_id = CGMainDisplayID();
        let mut count: u32 = 0;
        let active: Vec<CGDirectDisplayID> =
            if CGGetActiveDisplayList(0, ptr::null_mut(), &raw mut count) == 0 && count > 0 {
                let mut ids = vec![0u32; count as usize];
                let mut actual: u32 = 0;
                if CGGetActiveDisplayList(count, ids.as_mut_ptr(), &raw mut actual) == 0 {
                    ids.truncate(actual as usize);
                    ids
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

        let resolved = crate::display_profile::resolve_ordered_mac_display(
            main_id,
            &active,
            display_id,
        )?;
        if resolved == 0 || CGDisplayIsOnline(resolved) == 0 {
            return Err(format!("macOS display {resolved} is not online"));
        }
        Ok(resolved)
    }
}

unsafe fn cg_mode_to_info(mode: CGDisplayModeRef, mode_index: usize) -> DisplayModeInfo {
    // SAFETY: Caller passes a valid non-null `CGDisplayModeRef`.
    unsafe {
        let logical_w = CGDisplayModeGetWidth(mode) as u32;
        let logical_h = CGDisplayModeGetHeight(mode) as u32;
        let pixel_w = CGDisplayModeGetPixelWidth(mode) as u32;
        let pixel_h = CGDisplayModeGetPixelHeight(mode) as u32;
        let refresh_hz = CGDisplayModeGetRefreshRate(mode);
        let usable = CGDisplayModeIsUsableForDesktopGUI(mode);
        let scale_factor = if logical_w > 0 && pixel_w > 0 {
            (pixel_w as f32 / logical_w as f32).clamp(0.5, 4.0)
        } else {
            1.0
        };
        DisplayModeInfo {
            logical_width: logical_w,
            logical_height: logical_h,
            pixel_width: pixel_w.max(logical_w),
            pixel_height: pixel_h.max(logical_h),
            scale_factor,
            refresh_hz: if refresh_hz.is_finite() && refresh_hz > 0.0 {
                refresh_hz
            } else {
                0.0
            },
            usable_for_desktop: usable,
            mode_index,
        }
    }
}

unsafe fn copy_all_modes_array(cg_id: CGDirectDisplayID) -> CFArrayRef {
    // SAFETY: Standard CoreFoundation dictionary passing `kCGDisplayShowDuplicateLowResolutionModes`
    // with `kCFTypeDictionaryKeyCallBacks` and `kCFTypeDictionaryValueCallBacks` for CFType entries.
    unsafe {
        let keys = [kCGDisplayShowDuplicateLowResolutionModes.cast::<c_void>()];
        let vals = [kCFBooleanTrue.cast::<c_void>()];
        let opts = CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        );
        let arr = CGDisplayCopyAllDisplayModes(cg_id, opts);
        if !opts.is_null() {
            CFRelease(opts);
        }
        arr
    }
}

fn apply_cg_display_mode(cg_id: CGDirectDisplayID, mode: CGDisplayModeRef) -> Result<(), String> {
    // SAFETY: Atomic CoreGraphics display configuration transaction using `kCGConfigureForAppOnly`
    // so macOS automatically reverts to the user's session/permanent settings if the app exits.
    unsafe {
        let mut config: CGDisplayConfigRef = ptr::null_mut();
        let begin_err = CGBeginDisplayConfiguration(&raw mut config);
        if begin_err != 0 || config.is_null() {
            return Err(format!("CGBeginDisplayConfiguration failed ({begin_err})"));
        }
        let cfg_err = CGConfigureDisplayWithDisplayMode(config, cg_id, mode, ptr::null());
        if cfg_err != 0 {
            let _ = CGCancelDisplayConfiguration(config);
            return Err(format!(
                "CGConfigureDisplayWithDisplayMode failed ({cfg_err})"
            ));
        }
        // NOTE: `CGCompleteDisplayConfiguration` always releases `config` on both success and
        // error; never call `CGCancelDisplayConfiguration` afterward (would double-free).
        let complete_err = CGCompleteDisplayConfiguration(config, K_CG_CONFIGURE_FOR_APP_ONLY);
        if complete_err != 0 {
            return Err(format!(
                "CGCompleteDisplayConfiguration failed ({complete_err})"
            ));
        }
        Ok(())
    }
}

pub(crate) fn list_display_modes(display_id: u32) -> Result<Vec<DisplayModeInfo>, String> {
    let (_, _, modes) = query_display_modes_and_current(display_id)?;
    Ok(modes)
}

pub(crate) fn query_display_modes_and_current(
    display_id: u32,
) -> Result<(u32, DisplayModeInfo, Vec<DisplayModeInfo>), String> {
    let cg_id = resolve_cg_display(display_id)?;
    // SAFETY: Read-only CoreGraphics mode enumeration; all CF objects released before returning.
    unsafe {
        let cur_ref = CGDisplayCopyDisplayMode(cg_id);
        if cur_ref.is_null() {
            return Err(format!("CGDisplayCopyDisplayMode failed for display {cg_id}"));
        }
        let current = cg_mode_to_info(cur_ref, usize::MAX);
        CGDisplayModeRelease(cur_ref);

        let arr = copy_all_modes_array(cg_id);
        if arr.is_null() {
            return Err(format!(
                "CGDisplayCopyAllDisplayModes returned null for display {cg_id}"
            ));
        }
        let count = CFArrayGetCount(arr).max(0) as usize;
        let mut modes = Vec::with_capacity(count);
        for idx in 0..count {
            let mode_ref = CFArrayGetValueAtIndex(arr, idx.cast_signed());
            if mode_ref.is_null() {
                continue;
            }
            let info = cg_mode_to_info(mode_ref, idx);
            if info.usable_for_desktop
                && info.logical_width >= MIN_SAFE_DISPLAY_WIDTH
                && info.logical_height >= MIN_SAFE_DISPLAY_HEIGHT
            {
                modes.push(info);
            }
        }
        CFRelease(arr);
        Ok((cg_id, current, modes))
    }
}

pub(crate) fn apply_display_mode_for_cg_id(
    cg_id: CGDirectDisplayID,
    mode_index: usize,
) -> Result<MacSavedDisplayMode, String> {
    // SAFETY: Retains original mode, looks up exact advertised mode by index, applies transactionally.
    unsafe {
        if cg_id == 0 || CGDisplayIsOnline(cg_id) == 0 {
            return Err(format!("macOS display {cg_id} is not online"));
        }
        let orig_ref = CGDisplayCopyDisplayMode(cg_id);
        if orig_ref.is_null() {
            return Err(format!("CGDisplayCopyDisplayMode failed for display {cg_id}"));
        }
        let arr = copy_all_modes_array(cg_id);
        if arr.is_null() {
            CGDisplayModeRelease(orig_ref);
            return Err(format!(
                "CGDisplayCopyAllDisplayModes returned null for display {cg_id}"
            ));
        }
        let count = CFArrayGetCount(arr).max(0) as usize;
        if mode_index >= count {
            CFRelease(arr);
            CGDisplayModeRelease(orig_ref);
            return Err(format!(
                "display mode index {mode_index} out of bounds (available: {count})"
            ));
        }
        let target_ref = CGDisplayModeRetain(CFArrayGetValueAtIndex(arr, mode_index.cast_signed()));
        CFRelease(arr);

        if target_ref.is_null() {
            CGDisplayModeRelease(orig_ref);
            return Err(format!("display mode index {mode_index} was null"));
        }

        let res = apply_cg_display_mode(cg_id, target_ref);
        CGDisplayModeRelease(target_ref);
        match res {
            Ok(()) => Ok(MacSavedDisplayMode {
                display_id: cg_id,
                mode_ref: orig_ref,
            }),
            Err(err) => {
                CGDisplayModeRelease(orig_ref);
                Err(err)
            }
        }
    }
}
