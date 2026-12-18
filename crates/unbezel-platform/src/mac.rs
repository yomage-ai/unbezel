//! Native macOS (`CoreGraphics` / `CoreFoundation` / `ApplicationServices`) platform backend.
//!
//! Uses direct C ABI system framework bindings for zero-macro compilation reliability:
//! - `CGDisplayScreenSize` + `CGDisplayPixelsWide/High` for physical millimeter EDID dimensions
//! - `CGEventTapCreate` + `CFRunLoop` + `CGAssociateMouseAndMouseCursorPosition(false)` when locked
//! - `CGEventPost(kCGHIDEventTap)` for synthetic mouse/keyboard/scroll injection
//! - `pbpaste` / `pbcopy` lazy clipboard backend with echo suppression

#![allow(unsafe_code)]

use std::{
    ffi::c_void,
    io::Write as _,
    process::{Command, Stdio},
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::Instant,
};

use unbezel_proto::{
    ButtonState, CapturedScreen, DisplaySpec, Edge, KeyCode, KeyState, MouseButton, PayloadOffer,
    ScreenCaptureRequest,
};

use crate::{
    capture::process_png_bytes,
    error::PlatformError,
    keymap_mac::{keycode_to_mac_cgkeycode, mac_cgkeycode_to_keycode},
    latency::{HookDispatcher, HookLatencySnapshot, HookLatencyTracker},
    traits::{
        ClipboardBackend, EdgeCatcher, InputCapture, InputInjector, LocalClipboardMeta,
        PlatformBundle, PlatformEvent, ScreenCapture,
    },
};

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

type CGDirectDisplayID = u32;
type CGEventRef = *mut c_void;
type CGEventTapProxy = *mut c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFStringRef = *const c_void;

type CGEventTapCallBack = unsafe extern "C" fn(
    proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
const K_CG_HID_EVENT_TAP: u32 = 0;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_KEY_UP: u32 = 11;
const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_SCROLL_WHEEL: u32 = 22;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
const K_CG_EVENT_GESTURE: u32 = 29;
const K_CG_EVENT_MAGNIFY: u32 = 30;
const K_CG_EVENT_SWIPE: u32 = 31;
const K_CG_EVENT_PRESSURE: u32 = 34;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1: u32 = 11;
const K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2: u32 = 12;
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
const UNBEZEL_EVENT_TAG: i64 = 0x554E_425A;

const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGDisplayPixelsWide(display: CGDirectDisplayID) -> usize;
    fn CGDisplayPixelsHigh(display: CGDirectDisplayID) -> usize;
    fn CGDisplayScreenSize(display: CGDirectDisplayID) -> CGSize;
    fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
    fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
    fn CGDisplayHideCursor(display: CGDirectDisplayID) -> i32;
    fn CGDisplayShowCursor(display: CGDirectDisplayID) -> i32;
    fn CGSMainConnectionID() -> u32;
    fn CGSSetConnectionProperty(
        cid: u32,
        target_cid: u32,
        key: CFStringRef,
        value: CFBooleanRef,
    ) -> i32;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventCreateMouseEvent(
        source: *mut c_void,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: *mut c_void,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    fn CGEventCreateScrollWheelEvent(
        source: *mut c_void,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
    ) -> CGEventRef;
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

type CFDictionaryRef = *const c_void;
type CFBooleanRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    static kCFBooleanTrue: CFBooleanRef;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFDictionaryRef;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: CFRunLoopRef);
    fn CFRelease(cf: *const c_void);
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const core::ffi::c_char,
        encoding: u32,
    ) -> CFStringRef;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
}

/// Checks current macOS Accessibility and Screen Recording permissions without prompting.
pub fn check_permissions() -> crate::PermissionStatus {
    // SAFETY: Read-only TCC permission status queries on macOS.
    unsafe {
        crate::PermissionStatus {
            accessibility: AXIsProcessTrusted(),
            screen_recording: CGPreflightScreenCaptureAccess(),
            needs_accessibility_prompt: true,
            needs_screen_recording_prompt: true,
        }
    }
}

/// Triggers the native macOS TCC prompt so this app is registered into Privacy & Security lists.
pub fn request_permission(kind: crate::PermissionKind) -> bool {
    // SAFETY: Standard CoreFoundation / ApplicationServices / CoreGraphics permission prompt calls.
    unsafe {
        match kind {
            crate::PermissionKind::Accessibility => {
                let keys = [kAXTrustedCheckOptionPrompt.cast::<c_void>()];
                let vals = [kCFBooleanTrue];
                let dict = CFDictionaryCreate(
                    ptr::null(),
                    keys.as_ptr(),
                    vals.as_ptr(),
                    1,
                    ptr::null(),
                    ptr::null(),
                );
                if dict.is_null() {
                    AXIsProcessTrusted()
                } else {
                    let res = AXIsProcessTrustedWithOptions(dict);
                    CFRelease(dict);
                    res
                }
            }
            crate::PermissionKind::ScreenRecording => CGRequestScreenCaptureAccess(),
            crate::PermissionKind::LocalNetwork => true,
        }
    }
}

/// Opens the corresponding macOS System Settings privacy pane directly.
pub fn open_permission_settings(kind: crate::PermissionKind) -> Result<(), PlatformError> {
    let url = match kind {
        crate::PermissionKind::Accessibility => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        }
        crate::PermissionKind::ScreenRecording => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        }
        crate::PermissionKind::LocalNetwork => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_LocalNetwork"
        }
    };
    Command::new("open")
        .arg(url)
        .spawn()
        .map_err(|e| PlatformError::Os(format!("open System Settings failed: {e}")))?;
    Ok(())
}

#[derive(Debug)]
struct MacHookGlobals {
    dispatcher: HookDispatcher,
    origin: Instant,
    locked: AtomicBool,
    cursor_hidden: AtomicBool,
    anchor_x: f64,
    anchor_y: f64,
    last_flags: AtomicU64,
    tap_raw: AtomicUsize,
}

static MAC_GLOBALS: OnceLock<Arc<MacHookGlobals>> = OnceLock::new();

/// Enables macOS `WindowServer` background cursor hiding and mouse disassociation so
/// `CGDisplayHideCursor` and `CGAssociateMouseAndMouseCursorPosition(0)` work even when
/// Unbezel is not the foreground application (standard technique used by Synergy/Deskflow).
fn enable_background_cursor_control() {
    // SAFETY: Standard CoreGraphics connection property setter using a valid NUL-terminated UTF-8 CFString.
    unsafe {
        let key = CFStringCreateWithCString(
            ptr::null(),
            c"SetsCursorInBackground".as_ptr(),
            K_CF_STRING_ENCODING_UTF8,
        );
        if !key.is_null() {
            let cid = CGSMainConnectionID();
            let _ = CGSSetConnectionProperty(cid, cid, key, kCFBooleanTrue);
            CFRelease(key);
        }
    }
}

pub fn query_primary_display() -> DisplaySpec {
    // SAFETY: Read-only CoreGraphics display metric queries.
    unsafe {
        let id = CGMainDisplayID();
        let px_w = CGDisplayPixelsWide(id).max(1) as u32;
        let px_h = CGDisplayPixelsHigh(id).max(1) as u32;
        let mm = CGDisplayScreenSize(id);
        if mm.width > 50.0 && mm.height > 50.0 {
            DisplaySpec {
                pixel_width: px_w,
                pixel_height: px_h,
                physical_width_mm: mm.width as f32,
                physical_height_mm: mm.height as f32,
                scale_factor: 2.0,
            }
        } else {
            DisplaySpec::from_diagonal_inches(px_w, px_h, 14.2, 2.0)
        }
    }
}

pub fn start_macos_platform() -> Result<PlatformBundle, PlatformError> {
    // SAFETY: Read-only Accessibility trust check on macOS.
    let trusted = unsafe { AXIsProcessTrusted() };
    if !trusted {
        return Err(PlatformError::PermissionDenied(
            "macOS Accessibility permission required: System Settings -> Privacy & Security -> Accessibility -> enable terminal/unbezel-cli".to_owned(),
        ));
    }

    enable_background_cursor_control();
    let display = query_primary_display();
    let (tx, rx) = mpsc::sync_channel(4096);
    let tracker = Arc::new(HookLatencyTracker::new());
    let dispatcher = HookDispatcher::new(tx, tracker);

    let globals = Arc::new(MacHookGlobals {
        dispatcher,
        origin: Instant::now(),
        locked: AtomicBool::new(false),
        cursor_hidden: AtomicBool::new(false),
        anchor_x: f64::from(display.pixel_width) * 0.5,
        anchor_y: f64::from(display.pixel_height) * 0.5,
        last_flags: AtomicU64::new(0),
        tap_raw: AtomicUsize::new(0),
    });

    if MAC_GLOBALS.set(Arc::clone(&globals)).is_err() {
        return Err(PlatformError::Os(
            "macOS CGEventTap already initialized in this process".to_owned(),
        ));
    }

    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<usize, String>>(1);
    std::thread::Builder::new()
        .name("unbezel-mac-tap".to_owned())
        .spawn(move || run_mac_event_tap(&ready_tx))
        .map_err(|e| PlatformError::Os(format!("spawn mac tap thread failed: {e}")))?;

    let run_loop_raw = ready_rx
        .recv()
        .map_err(|_| PlatformError::Os("mac tap thread exited early".to_owned()))?
        .map_err(PlatformError::Os)?;

    Ok(PlatformBundle {
        capture: Arc::new(MacInputCapture {
            globals,
            run_loop_raw,
        }),
        injector: Arc::new(MacInputInjector::new()),
        clipboard: Arc::new(MacClipboardBackend::new()),
        edge_catcher: Arc::new(MacEdgeCatcher),
        screen_capture: Arc::new(MacScreenCapture::new()),
        events: rx,
    })
}

fn run_mac_event_tap(ready_tx: &mpsc::SyncSender<Result<usize, String>>) {
    let mask: u64 = (1 << K_CG_EVENT_MOUSE_MOVED)
        | (1 << K_CG_EVENT_LEFT_MOUSE_DOWN)
        | (1 << K_CG_EVENT_LEFT_MOUSE_UP)
        | (1 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
        | (1 << K_CG_EVENT_RIGHT_MOUSE_UP)
        | (1 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
        | (1 << K_CG_EVENT_RIGHT_MOUSE_DRAGGED)
        | (1 << K_CG_EVENT_OTHER_MOUSE_DOWN)
        | (1 << K_CG_EVENT_OTHER_MOUSE_UP)
        | (1 << K_CG_EVENT_OTHER_MOUSE_DRAGGED)
        | (1 << K_CG_EVENT_KEY_DOWN)
        | (1 << K_CG_EVENT_KEY_UP)
        | (1 << K_CG_EVENT_FLAGS_CHANGED)
        | (1 << K_CG_EVENT_SCROLL_WHEEL)
        | (1 << K_CG_EVENT_GESTURE)
        | (1 << K_CG_EVENT_MAGNIFY)
        | (1 << K_CG_EVENT_SWIPE)
        | (1 << K_CG_EVENT_PRESSURE);

    // SAFETY: Installs a CoreGraphics active event tap (preferring HID tap so clicks, hover,
    // Dock, and Force Touch are intercepted before WindowServer; falling back to Session tap).
    unsafe {
        let mut tap = CGEventTapCreate(
            K_CG_HID_EVENT_TAP,
            K_CG_HEAD_INSERT_EVENT_TAP,
            K_CG_EVENT_TAP_OPTION_DEFAULT,
            mask,
            mac_event_tap_callback,
            ptr::null_mut(),
        );
        if tap.is_null() {
            tap = CGEventTapCreate(
                K_CG_SESSION_EVENT_TAP,
                K_CG_HEAD_INSERT_EVENT_TAP,
                K_CG_EVENT_TAP_OPTION_DEFAULT,
                mask,
                mac_event_tap_callback,
                ptr::null_mut(),
            );
        }
        if tap.is_null() {
            let _ = ready_tx.send(Err("CGEventTapCreate returned null".to_owned()));
            return;
        }
        let source = CFMachPortCreateRunLoopSource(ptr::null(), tap, 0);
        let rl = CFRunLoopGetCurrent();
        CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
        if let Some(g) = MAC_GLOBALS.get() {
            g.tap_raw.store(tap as usize, Ordering::Release);
        }
        CGEventTapEnable(tap, true);
        let _ = ready_tx.send(Ok(rl as usize));
        CFRunLoopRun();
        if let Some(g) = MAC_GLOBALS.get() {
            g.tap_raw.store(0, Ordering::Release);
        }
        CFRelease(source);
        CFRelease(tap);
    }
}

#[allow(clippy::too_many_lines)]
unsafe extern "C" fn mac_event_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    _user_info: *mut c_void,
) -> CGEventRef {
    if let Some(g) = MAC_GLOBALS.get() {
        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            let tap = g.tap_raw.load(Ordering::Acquire) as CFMachPortRef;
            if !tap.is_null() {
                // SAFETY: Re-enables our own live CGEventTap immediately after macOS timeout disable.
                unsafe {
                    CGEventTapEnable(tap, true);
                }
            }
            return event;
        }
        let now_ms = g.origin.elapsed().as_millis() as u64;
        let locked = g.locked.load(Ordering::Acquire);
        // SAFETY: `event` is a valid CoreGraphics event pointer during the callback.
        unsafe {
            if CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA) == UNBEZEL_EVENT_TAG {
                return event;
            }
            match event_type {
                K_CG_EVENT_MOUSE_MOVED
                | K_CG_EVENT_LEFT_MOUSE_DRAGGED
                | K_CG_EVENT_RIGHT_MOUSE_DRAGGED
                | K_CG_EVENT_OTHER_MOUSE_DRAGGED => {
                    let dx = CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_X) as f32;
                    let dy = CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_Y) as f32;
                    if locked {
                        if dx != 0.0 || dy != 0.0 {
                            g.dispatcher.dispatch(PlatformEvent::PointerDelta {
                                dx_px: dx,
                                dy_px: dy,
                                now_ms,
                            });
                        }
                        // Guard against macOS Trackpad / WindowServer re-associating cursor in background.
                        let loc = CGEventGetLocation(event);
                        if (loc.x - g.anchor_x).abs() > 2.0 || (loc.y - g.anchor_y).abs() > 2.0 {
                            let _ = CGAssociateMouseAndMouseCursorPosition(0);
                            let _ = CGWarpMouseCursorPosition(CGPoint {
                                x: g.anchor_x,
                                y: g.anchor_y,
                            });
                        }
                        return ptr::null_mut();
                    }
                    let loc = CGEventGetLocation(event);
                    g.dispatcher.dispatch(PlatformEvent::PointerMove {
                        x_px: loc.x as f32,
                        y_px: loc.y as f32,
                        dx_px: dx,
                        dy_px: dy,
                        now_ms,
                    });
                }
                K_CG_EVENT_LEFT_MOUSE_DOWN | K_CG_EVENT_LEFT_MOUSE_UP => {
                    let state = if event_type == K_CG_EVENT_LEFT_MOUSE_DOWN {
                        ButtonState::Down
                    } else {
                        ButtonState::Up
                    };
                    g.dispatcher.dispatch(PlatformEvent::MouseButton {
                        button: MouseButton::Left,
                        state,
                    });
                    if locked {
                        return ptr::null_mut();
                    }
                }
                K_CG_EVENT_RIGHT_MOUSE_DOWN | K_CG_EVENT_RIGHT_MOUSE_UP => {
                    let state = if event_type == K_CG_EVENT_RIGHT_MOUSE_DOWN {
                        ButtonState::Down
                    } else {
                        ButtonState::Up
                    };
                    g.dispatcher.dispatch(PlatformEvent::MouseButton {
                        button: MouseButton::Right,
                        state,
                    });
                    if locked {
                        return ptr::null_mut();
                    }
                }
                K_CG_EVENT_OTHER_MOUSE_DOWN | K_CG_EVENT_OTHER_MOUSE_UP => {
                    let state = if event_type == K_CG_EVENT_OTHER_MOUSE_DOWN {
                        ButtonState::Down
                    } else {
                        ButtonState::Up
                    };
                    g.dispatcher.dispatch(PlatformEvent::MouseButton {
                        button: MouseButton::Middle,
                        state,
                    });
                    if locked {
                        return ptr::null_mut();
                    }
                }
                K_CG_EVENT_KEY_DOWN | K_CG_EVENT_KEY_UP => {
                    let kc = CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16;
                    let code = mac_cgkeycode_to_keycode(kc);
                    let state = if event_type == K_CG_EVENT_KEY_DOWN {
                        KeyState::Down
                    } else {
                        KeyState::Up
                    };
                    g.dispatcher
                        .dispatch(PlatformEvent::Key { code, state, now_ms });
                    if locked {
                        return ptr::null_mut();
                    }
                }
                K_CG_EVENT_FLAGS_CHANGED => {
                    let flags = CGEventGetFlags(event);
                    let prev = g.last_flags.swap(flags, Ordering::AcqRel);
                    let diff = flags ^ prev;
                    for (mask, code) in [
                        (K_CG_EVENT_FLAG_MASK_SHIFT, KeyCode::ShiftLeft),
                        (K_CG_EVENT_FLAG_MASK_CONTROL, KeyCode::ControlLeft),
                        (K_CG_EVENT_FLAG_MASK_ALTERNATE, KeyCode::AltLeft),
                        (K_CG_EVENT_FLAG_MASK_COMMAND, KeyCode::MetaLeft),
                    ] {
                        if diff & mask != 0 {
                            let state = if flags & mask != 0 {
                                KeyState::Down
                            } else {
                                KeyState::Up
                            };
                            g.dispatcher.dispatch(PlatformEvent::Key {
                                code,
                                state,
                                now_ms,
                            });
                        }
                    }
                    if locked {
                        return ptr::null_mut();
                    }
                }
                K_CG_EVENT_SCROLL_WHEEL => {
                    let dy = CGEventGetIntegerValueField(
                        event,
                        K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1,
                    ) as f32;
                    let dx = CGEventGetIntegerValueField(
                        event,
                        K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2,
                    ) as f32;
                    g.dispatcher
                        .dispatch(PlatformEvent::Scroll { dx, dy, now_ms });
                    if locked {
                        return ptr::null_mut();
                    }
                }
                K_CG_EVENT_GESTURE | K_CG_EVENT_MAGNIFY | K_CG_EVENT_SWIPE
                | K_CG_EVENT_PRESSURE
                    if locked =>
                {
                    return ptr::null_mut();
                }
                _ => {}
            }
        }
    }
    event
}

#[derive(Debug)]
struct MacInputCapture {
    globals: Arc<MacHookGlobals>,
    run_loop_raw: usize,
}

impl Drop for MacInputCapture {
    fn drop(&mut self) {
        // SAFETY: Restores cursor visibility/association and stops the dedicated CFRunLoop thread.
        unsafe {
            let _ = CGAssociateMouseAndMouseCursorPosition(1);
            if self.globals.cursor_hidden.swap(false, Ordering::AcqRel) {
                let _ = CGDisplayShowCursor(CGMainDisplayID());
            }
            if self.run_loop_raw != 0 {
                CFRunLoopStop(self.run_loop_raw as CFRunLoopRef);
            }
        }
    }
}

impl InputCapture for MacInputCapture {
    fn set_capture_locked(&self, locked: bool) -> Result<(), PlatformError> {
        self.globals.locked.store(locked, Ordering::Release);
        let tap = self.globals.tap_raw.load(Ordering::Acquire) as CFMachPortRef;
        // SAFETY: Ensures event tap is active, hides & pins cursor while controlling a remote peer,
        // and restores cursor visibility & association on unlock.
        unsafe {
            if !tap.is_null() {
                CGEventTapEnable(tap, true);
            }
            if locked {
                enable_background_cursor_control();
                let _ = CGWarpMouseCursorPosition(CGPoint {
                    x: self.globals.anchor_x,
                    y: self.globals.anchor_y,
                });
                let _ = CGAssociateMouseAndMouseCursorPosition(0);
                if self
                    .globals
                    .cursor_hidden
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let _ = CGDisplayHideCursor(CGMainDisplayID());
                }
            } else {
                let _ = CGAssociateMouseAndMouseCursorPosition(1);
                if self.globals.cursor_hidden.swap(false, Ordering::AcqRel) {
                    let _ = CGDisplayShowCursor(CGMainDisplayID());
                }
            }
        }
        Ok(())
    }

    fn release_and_warp(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        self.globals.locked.store(false, Ordering::Release);
        let tap = self.globals.tap_raw.load(Ordering::Acquire) as CFMachPortRef;
        // SAFETY: Restores local cursor association/visibility, ensures tap enabled, and warps to crossing point.
        unsafe {
            if !tap.is_null() {
                CGEventTapEnable(tap, true);
            }
            let _ = CGAssociateMouseAndMouseCursorPosition(1);
            let _ = CGWarpMouseCursorPosition(CGPoint {
                x: f64::from(x_px),
                y: f64::from(y_px),
            });
            if self.globals.cursor_hidden.swap(false, Ordering::AcqRel) {
                let _ = CGDisplayShowCursor(CGMainDisplayID());
            }
        }
        Ok(())
    }

    fn hook_latency_snapshot(&self) -> HookLatencySnapshot {
        self.globals.dispatcher.tracker().snapshot()
    }
}

#[derive(Debug)]
struct MacInputInjector {
    cursor: Mutex<(f64, f64)>,
    held_keys: Mutex<Vec<KeyCode>>,
    held_buttons: Mutex<Vec<MouseButton>>,
}

impl MacInputInjector {
    fn new() -> Self {
        Self {
            cursor: Mutex::new((200.0, 200.0)),
            held_keys: Mutex::new(Vec::with_capacity(16)),
            held_buttons: Mutex::new(Vec::with_capacity(8)),
        }
    }

    fn modifier_flags(held_keys: &[KeyCode]) -> u64 {
        let mut flags = 0u64;
        for &k in held_keys {
            match k {
                KeyCode::ShiftLeft | KeyCode::ShiftRight => flags |= K_CG_EVENT_FLAG_MASK_SHIFT,
                KeyCode::ControlLeft | KeyCode::ControlRight => {
                    flags |= K_CG_EVENT_FLAG_MASK_CONTROL;
                }
                KeyCode::AltLeft | KeyCode::AltRight => flags |= K_CG_EVENT_FLAG_MASK_ALTERNATE,
                KeyCode::MetaLeft | KeyCode::MetaRight => flags |= K_CG_EVENT_FLAG_MASK_COMMAND,
                _ => {}
            }
        }
        flags
    }

    fn post_key_raw(code: KeyCode, state: KeyState, flags: u64) {
        let Some(kc) = keycode_to_mac_cgkeycode(code) else {
            return;
        };
        // SAFETY: Allocates, tags, posts, and releases a single CoreGraphics keyboard event.
        unsafe {
            let ev = CGEventCreateKeyboardEvent(ptr::null_mut(), kc, state == KeyState::Down);
            if !ev.is_null() {
                CGEventSetFlags(ev, flags);
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    fn move_event_type_and_button(&self) -> (u32, u32) {
        let guard = self.held_buttons.lock().expect("buttons lock");
        if guard.contains(&MouseButton::Left) {
            (K_CG_EVENT_LEFT_MOUSE_DRAGGED, 0)
        } else if guard.contains(&MouseButton::Right) {
            (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, 1)
        } else if guard.contains(&MouseButton::Middle) {
            (K_CG_EVENT_OTHER_MOUSE_DRAGGED, 2)
        } else {
            (K_CG_EVENT_MOUSE_MOVED, 0)
        }
    }
}

impl InputInjector for MacInputInjector {
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let (nx, ny) = {
            let mut guard = self.cursor.lock().expect("cursor lock");
            guard.0 = (guard.0 + f64::from(dx)).max(0.0);
            guard.1 = (guard.1 + f64::from(dy)).max(0.0);
            *guard
        };
        let (ev_type, btn_num) = self.move_event_type_and_button();
        let flags = Self::modifier_flags(&self.held_keys.lock().expect("keys lock"));
        // SAFETY: Posts synthetic mouse move/drag event and releases CF object.
        unsafe {
            let ev = CGEventCreateMouseEvent(ptr::null_mut(), ev_type, CGPoint { x: nx, y: ny }, btn_num);
            if !ev.is_null() {
                CGEventSetFlags(ev, flags);
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
        Ok(())
    }

    fn warp_absolute(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        let (nx, ny) = (f64::from(x_px).max(0.0), f64::from(y_px).max(0.0));
        if let Ok(mut guard) = self.cursor.lock() {
            *guard = (nx, ny);
        }
        let (ev_type, btn_num) = self.move_event_type_and_button();
        let flags = Self::modifier_flags(&self.held_keys.lock().expect("keys lock"));
        // SAFETY: Warps cursor and posts synthetic mouse move/drag event for UI hover/drag fidelity.
        unsafe {
            if ev_type == K_CG_EVENT_MOUSE_MOVED {
                CGWarpMouseCursorPosition(CGPoint { x: nx, y: ny });
            }
            let ev = CGEventCreateMouseEvent(ptr::null_mut(), ev_type, CGPoint { x: nx, y: ny }, btn_num);
            if !ev.is_null() {
                CGEventSetFlags(ev, flags);
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
        Ok(())
    }

    fn scroll(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let flags = Self::modifier_flags(&self.held_keys.lock().expect("keys lock"));
        // SAFETY: Posts synthetic 2-axis CoreGraphics scroll event and releases CF object.
        unsafe {
            let ev = CGEventCreateScrollWheelEvent(
                ptr::null_mut(),
                1,
                2,
                dy.round() as i32,
                dx.round() as i32,
            );
            if !ev.is_null() {
                CGEventSetFlags(ev, flags);
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
        Ok(())
    }

    fn key(&self, code: KeyCode, state: KeyState) -> Result<(), PlatformError> {
        let flags = {
            let mut guard = self.held_keys.lock().expect("keys lock");
            match state {
                KeyState::Down => {
                    if !guard.contains(&code) {
                        guard.push(code);
                    }
                }
                KeyState::Up => guard.retain(|k| *k != code),
            }
            Self::modifier_flags(&guard)
        };
        Self::post_key_raw(code, state, flags);
        Ok(())
    }

    fn mouse_button(&self, button: MouseButton, state: ButtonState) -> Result<(), PlatformError> {
        let (x, y) = *self.cursor.lock().expect("cursor lock");
        if let Ok(mut guard) = self.held_buttons.lock() {
            match state {
                ButtonState::Down => {
                    if !guard.contains(&button) {
                        guard.push(button);
                    }
                }
                ButtonState::Up => guard.retain(|b| *b != button),
            }
        }
        let (ev_type, btn_num) = match (button, state) {
            (MouseButton::Left, ButtonState::Down) => (K_CG_EVENT_LEFT_MOUSE_DOWN, 0),
            (MouseButton::Left, ButtonState::Up) => (K_CG_EVENT_LEFT_MOUSE_UP, 0),
            (MouseButton::Right, ButtonState::Down) => (K_CG_EVENT_RIGHT_MOUSE_DOWN, 1),
            (MouseButton::Right, ButtonState::Up) => (K_CG_EVENT_RIGHT_MOUSE_UP, 1),
            (MouseButton::Middle, ButtonState::Down) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 2),
            (MouseButton::Middle, ButtonState::Up) => (K_CG_EVENT_OTHER_MOUSE_UP, 2),
            _ => return Ok(()),
        };
        let flags = Self::modifier_flags(&self.held_keys.lock().expect("keys lock"));
        // SAFETY: Posts synthetic mouse button event and releases CF object.
        unsafe {
            let ev = CGEventCreateMouseEvent(ptr::null_mut(), ev_type, CGPoint { x, y }, btn_num);
            if !ev.is_null() {
                CGEventSetFlags(ev, flags);
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), PlatformError> {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        for chunk in utf16.chunks(16) {
            // SAFETY: Allocates, attaches UTF-16 slice, tags, posts, and releases synthetic key pair.
            unsafe {
                let down = CGEventCreateKeyboardEvent(ptr::null_mut(), 0, true);
                if !down.is_null() {
                    CGEventKeyboardSetUnicodeString(down, chunk.len(), chunk.as_ptr());
                    CGEventSetIntegerValueField(down, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
                    CGEventPost(K_CG_HID_EVENT_TAP, down);
                    CFRelease(down);
                }
                let up = CGEventCreateKeyboardEvent(ptr::null_mut(), 0, false);
                if !up.is_null() {
                    CGEventKeyboardSetUnicodeString(up, chunk.len(), chunk.as_ptr());
                    CGEventSetIntegerValueField(up, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
                    CGEventPost(K_CG_HID_EVENT_TAP, up);
                    CFRelease(up);
                }
            }
        }
        Ok(())
    }

    fn release_all(&self) -> Result<(), PlatformError> {
        if let Ok(mut keys) = self.held_keys.lock() {
            for code in keys.drain(..) {
                Self::post_key_raw(code, KeyState::Up, 0);
            }
        }
        if let Ok(mut buttons) = self.held_buttons.lock() {
            for button in buttons.drain(..) {
                let _ = self.mouse_button(button, ButtonState::Up);
            }
        }
        Ok(())
    }

    fn cursor_position(&self) -> (f32, f32) {
        let (x, y) = *self.cursor.lock().expect("cursor lock");
        (x as f32, y as f32)
    }

    fn held_keys(&self) -> Vec<KeyCode> {
        self.held_keys.lock().expect("keys lock").clone()
    }

    fn held_buttons(&self) -> Vec<MouseButton> {
        self.held_buttons.lock().expect("buttons lock").clone()
    }
}

/// Creates a standalone macOS clipboard backend without installing input hooks
/// or requiring Accessibility permission.
pub fn create_local_clipboard() -> Arc<dyn ClipboardBackend> {
    Arc::new(MacClipboardBackend::new())
}

#[derive(Debug)]
struct MacClipboardBackend {
    seq: AtomicU64,
    last_hash: Mutex<Option<[u8; 32]>>,
    pending_remote_offer: Mutex<Option<PayloadOffer>>,
}

impl MacClipboardBackend {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            last_hash: Mutex::new(None),
            pending_remote_offer: Mutex::new(None),
        }
    }
}

impl ClipboardBackend for MacClipboardBackend {
    fn read_local_meta(&self) -> Result<Option<LocalClipboardMeta>, PlatformError> {
        let out = Command::new("pbpaste")
            .output()
            .map_err(|e| PlatformError::Clipboard(format!("pbpaste failed: {e}")))?;
        if out.stdout.is_empty() {
            return Ok(None);
        }
        let hash = simple_fnv_digest(&out.stdout);
        let mut guard = self.last_hash.lock().expect("lock");
        if guard.as_ref() == Some(&hash) {
            return Ok(None);
        }
        *guard = Some(hash);
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Some(LocalClipboardMeta {
            sequence: seq,
            mime_types: vec!["text/plain".to_owned()],
            total_bytes: out.stdout.len() as u64,
        }))
    }

    fn read_local_bytes(&self, mime_type: &str) -> Result<Vec<u8>, PlatformError> {
        if mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "macOS pbpaste backend supports text/plain (requested {mime_type})"
            )));
        }
        let out = Command::new("pbpaste")
            .output()
            .map_err(|e| PlatformError::Clipboard(format!("pbpaste failed: {e}")))?;
        Ok(out.stdout)
    }

    fn advertise_remote_lazy(&self, offer: &PayloadOffer) -> Result<(), PlatformError> {
        if let Ok(mut guard) = self.pending_remote_offer.lock() {
            *guard = Some(offer.clone());
        }
        Ok(())
    }

    fn write_local_bytes(&self, mime_type: &str, bytes: &[u8]) -> Result<(), PlatformError> {
        if mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "macOS pbcopy backend supports text/plain (requested {mime_type})"
            )));
        }
        let mut child = Command::new("pbcopy")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| PlatformError::Clipboard(format!("pbcopy spawn failed: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(bytes)
                .map_err(|e| PlatformError::Clipboard(format!("pbcopy write failed: {e}")))?;
        }
        let _ = child.wait();
        if let Ok(mut guard) = self.last_hash.lock() {
            *guard = Some(simple_fnv_digest(bytes));
        }
        Ok(())
    }
}

fn simple_fnv_digest(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    out[..8].copy_from_slice(&h.to_le_bytes());
    out[8..16].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
    out
}

#[derive(Debug)]
struct MacEdgeCatcher;

impl EdgeCatcher for MacEdgeCatcher {
    fn set_active_edge(
        &self,
        _edge: Option<Edge>,
        _shelf_item_count: usize,
    ) -> Result<(), PlatformError> {
        Ok(())
    }
}

#[derive(Debug)]
struct MacScreenCapture {
    seq: AtomicU64,
}

impl MacScreenCapture {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
        }
    }
}

impl ScreenCapture for MacScreenCapture {
    fn capture_screen(
        &self,
        req: &ScreenCaptureRequest,
    ) -> Result<CapturedScreen, PlatformError> {
        let display = query_primary_display();
        let id = self.seq.fetch_add(1, Ordering::Relaxed);
        let tmp_path = std::env::temp_dir().join(format!(
            "unbezel-capture-{}-{id}.png",
            std::process::id()
        ));

        let mut cmd = Command::new("/usr/sbin/screencapture");
        cmd.arg("-x").arg("-t").arg("png");
        if let Some(region) = req.region {
            cmd.arg("-R").arg(format!(
                "{},{},{},{}",
                region.x, region.y, region.width, region.height
            ));
        }
        cmd.arg(&tmp_path);

        let status = cmd
            .status()
            .map_err(|e| PlatformError::Os(format!("screencapture spawn failed: {e}")))?;
        if !status.success() {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(PlatformError::PermissionDenied(
                "macOS screencapture failed (grant Screen Recording permission in System Settings -> Privacy & Security -> Screen & System Audio Recording)".to_owned(),
            ));
        }

        let raw = std::fs::read(&tmp_path)
            .map_err(|e| PlatformError::Os(format!("read captured png failed: {e}")))?;
        let _ = std::fs::remove_file(&tmp_path);

        let (width, height, bytes) = process_png_bytes(&raw, req.max_width)?;
        let (logical_width, logical_height) = req.region.map_or(
            (display.pixel_width, display.pixel_height),
            |r| (r.width.max(1), r.height.max(1)),
        );
        let scale_factor = (width as f32) / (logical_width.max(1) as f32);

        Ok(CapturedScreen {
            request_id: req.request_id,
            width,
            height,
            logical_width,
            logical_height,
            scale_factor,
            mime_type: "image/png".to_owned(),
            bytes,
        })
    }
}
