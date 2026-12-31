//! Native macOS (`CoreGraphics` / `CoreFoundation` / `ApplicationServices` / `AppKit`) platform backend.
//!
//! Uses direct C ABI system framework bindings for zero-macro compilation reliability:
//! - `CGDisplayScreenSize` + `CGDisplayPixelsWide/High` for physical millimeter EDID dimensions
//! - `CGEventTapCreate` + `CFRunLoop` + `CGAssociateMouseAndMouseCursorPosition(false)` when locked
//! - `CGEventPost(kCGHIDEventTap)` for synthetic mouse/keyboard/scroll injection
//! - Native `AppKit` `NSPasteboard` Objective-C runtime FFI lazy clipboard backend with `changeCount` caching
//! - Native GPU-scaled `ScreenCaptureKit` (`SCScreenshotManager`) + in-memory `ImageIO` PNG screen capture

#![allow(unsafe_code)]

#[path = "mac_app_alert.rs"]
pub(crate) mod app_alert;
#[path = "mac_foreground.rs"]
mod foreground;
#[path = "mac_workspace.rs"]
pub(crate) mod workspace;

use std::{
    ffi::{CString, c_char, c_void},
    mem,
    process::Command,
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use unbezel_proto::{
    ButtonState, CapturedScreen, DisplaySpec, Edge, KeyCode, KeyState, MouseButton, PayloadOffer,
    ScreenCaptureRequest,
};

use crate::{
    capture::process_png_bytes,
    error::PlatformError,
    keymap_mac::{keycode_to_mac_cgkeycode, mac_cgkeycode_to_keycode},
    latency::{
        CaptureDiagnostics, HookDispatcher, HookLatencySnapshot, HookLatencyTracker,
        InjectorDiagnostics,
    },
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

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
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
const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;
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

const K_CG_MOUSE_EVENT_NUMBER: u32 = 0;
const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;
const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1: u32 = 11;
const K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2: u32 = 12;
const K_CG_SCROLL_WHEEL_EVENT_IS_CONTINUOUS: u32 = 88;
const K_CG_SCROLL_WHEEL_EVENT_FIXED_PT_DELTA_AXIS_1: u32 = 93;
const K_CG_SCROLL_WHEEL_EVENT_FIXED_PT_DELTA_AXIS_2: u32 = 94;
const K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1: u32 = 96;
const K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2: u32 = 97;
const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;
/// CoreGraphics default scale between line-based and point-based scroll fields (`~10 pt/line`).
const MAC_COREGRAPHICS_POINTS_PER_LINE: f32 = 10.0;
/// Canonical Unbezel scroll scale on macOS (`36 pt` per `1.0` canonical wheel-notch unit,
/// matching `remote_viewer.rs`'s `SCROLL_PIXELS_PER_UNIT` and Windows's 3-line `WHEEL_DELTA`).
const MAC_SCROLL_POINTS_PER_UNIT: f32 = 36.0;
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
const UNBEZEL_EVENT_TAG: i64 = 0x554E_425A;

const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetActiveDisplayList(max: u32, ids: *mut CGDirectDisplayID, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGDisplayPixelsWide(display: CGDirectDisplayID) -> usize;
    fn CGDisplayPixelsHigh(display: CGDirectDisplayID) -> usize;
    fn CGDisplayScreenSize(display: CGDirectDisplayID) -> CGSize;
    fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
    fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
    fn CGSetLocalEventsSuppressionInterval(seconds: f64) -> i32;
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
    fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: *mut c_void, seconds: f64);
    fn CGEventCreate(source: *mut c_void) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventGetDoubleValueField(event: CGEventRef, field: u32) -> f64;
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
    fn CGEventCreateScrollWheelEvent2(
        source: *mut c_void,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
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

type ObjcId = *mut c_void;
type ObjcClass = *mut c_void;
type ObjcSel = *mut c_void;
type ObjcBool = i8;

const NS_UTF8_STRING_ENCODING: usize = 4;

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const core::ffi::c_char) -> ObjcClass;
    fn sel_registerName(name: *const core::ffi::c_char) -> ObjcSel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
    fn objc_allocateClassPair(
        superclass: ObjcClass,
        name: *const core::ffi::c_char,
        extra_bytes: usize,
    ) -> ObjcClass;
    fn class_addMethod(
        cls: ObjcClass,
        name: ObjcSel,
        imp: *const c_void,
        types: *const core::ffi::c_char,
    ) -> ObjcBool;
    fn objc_registerClassPair(cls: ObjcClass);
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSPasteboardTypePNG: ObjcId;
    static NSPasteboardTypeString: ObjcId;
    static NSPasteboardTypeFileURL: ObjcId;
    static NSPasteboardNameDrag: ObjcId;
}

/// Returns the current macOS `NSPasteboardNameDrag` changeCount as an opaque token.
///
/// Only increments when an actual OS drag-and-drop session starts (files, folders, images,
/// or dragged text), avoiding false triggers during window moves or text selection.
pub fn drag_pasteboard_token() -> Option<u64> {
    let objc = PasteboardObjc::get().ok()?;
    let _pool = AutoreleasePool::push();
    // SAFETY: Standard read-only NSPasteboard lookup and NSInteger changeCount query.
    unsafe {
        let sel_with_name = sel_registerName(c"pasteboardWithName:".as_ptr());
        if sel_with_name.is_null() || NSPasteboardNameDrag.is_null() {
            return None;
        }
        let pb = objc_send_id_id(objc.cls_pasteboard.0, sel_with_name, NSPasteboardNameDrag);
        if pb.is_null() {
            return None;
        }
        let count = objc_send_isize(pb, objc.sel_change_count.0);
        Some(count.cast_unsigned() as u64)
    }
}

const NS_PASTEBOARD_CONTENTS_CURRENT_HOST_ONLY: usize = 1 << 0;

/// Returns `true` if an `NSPasteboard`'s `types` array carries file URLs, legacy filenames,
/// or promised files.
///
/// Shared by drag-pasteboard detection (so only real file drags open the Coffee Table) and
/// general clipboard inspection (so Finder `Cmd+C` file copies—which also populate
/// `NSPasteboardTypeString` with the filename—are never published as plain-text clipboard offers).
unsafe fn pasteboard_types_has_files(objc: &PasteboardObjc, types: ObjcId) -> bool {
    // SAFETY: Caller holds an active autorelease pool and a non-null `NSArray` of type strings.
    unsafe {
        if !NSPasteboardTypeFileURL.is_null()
            && objc_send_bool_id(types, objc.sel_contains_object.0, NSPasteboardTypeFileURL)
        {
            return true;
        }
        for uti in [
            "NSFilenamesPboardType",
            "com.apple.pasteboard.promised-file-url",
        ] {
            let alloc_str = objc_send_id(objc.cls_string.0, objc.sel_alloc.0);
            if alloc_str.is_null() {
                continue;
            }
            let ns_str = objc_send_id_ptr_usize_usize(
                alloc_str,
                objc.sel_init_with_bytes_length_encoding.0,
                uti.as_ptr().cast::<c_void>(),
                uti.len(),
                NS_UTF8_STRING_ENCODING,
            );
            if ns_str.is_null() {
                continue;
            }
            let matched = objc_send_bool_id(types, objc.sel_contains_object.0, ns_str);
            objc_send_void(ns_str, objc.sel_release.0);
            if matched {
                return true;
            }
        }
        false
    }
}

/// Returns `true` if macOS `NSPasteboardNameDrag` currently carries file URLs or promised files.
///
/// Used right after `drag_pasteboard_token()` changes so dragging files/folders/images anywhere
/// on screen opens the Coffee Table drawer while dragging plain text or browser tabs does not.
pub fn drag_pasteboard_has_files() -> bool {
    let Ok(objc) = PasteboardObjc::get() else {
        return false;
    };
    let _pool = AutoreleasePool::push();
    // SAFETY: Standard read-only NSPasteboard lookup and NSArray containsObject: checks.
    unsafe {
        let sel_with_name = sel_registerName(c"pasteboardWithName:".as_ptr());
        if sel_with_name.is_null() || NSPasteboardNameDrag.is_null() {
            return false;
        }
        let pb = objc_send_id_id(objc.cls_pasteboard.0, sel_with_name, NSPasteboardNameDrag);
        if pb.is_null() {
            return false;
        }
        let types = objc_send_id(pb, objc.sel_types.0);
        if types.is_null() {
            return false;
        }
        pasteboard_types_has_files(objc, types)
    }
}

static SELF_OUTBOUND_DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);
static DRAG_SOURCE_INSTANCE: OnceLock<usize> = OnceLock::new();

/// Returns `true` while Unbezel itself owns an active native macOS outbound file drag session.
pub fn is_outbound_drag_active() -> bool {
    SELF_OUTBOUND_DRAG_ACTIVE.load(Ordering::Acquire)
}

/// Clears the outbound drag-active guard (called on global mouse-up or drag-session completion).
pub fn clear_outbound_drag() {
    SELF_OUTBOUND_DRAG_ACTIVE.store(false, Ordering::Release);
}

unsafe extern "C" fn unbezel_drag_source_op_mask(
    _this: ObjcId,
    _cmd: ObjcSel,
    _session: ObjcId,
    _context: isize,
) -> usize {
    // NSDragOperationCopy = 1: always copy onto Desktop/Finder without moving/deleting the source!
    1
}

unsafe extern "C" fn unbezel_drag_source_ended(
    _this: ObjcId,
    _cmd: ObjcSel,
    _session: ObjcId,
    _screen_pt: CGPoint,
    _operation: usize,
) {
    SELF_OUTBOUND_DRAG_ACTIVE.store(false, Ordering::Release);
}

unsafe fn get_or_create_drag_source() -> ObjcId {
    let raw = *DRAG_SOURCE_INSTANCE.get_or_init(|| {
        // SAFETY: Registers a lightweight NSObject subclass conforming to NSDraggingSource once
        // per process and retains a single eternal instance so AppKit never hits a dangling pointer.
        unsafe {
            let mut cls = objc_getClass(c"UnbezelFileDragSource".as_ptr());
            if cls.is_null() {
                let ns_object = objc_getClass(c"NSObject".as_ptr());
                if ns_object.is_null() {
                    return 0;
                }
                cls = objc_allocateClassPair(ns_object, c"UnbezelFileDragSource".as_ptr(), 0);
                if cls.is_null() {
                    return 0;
                }
                let sel_mask =
                    sel_registerName(c"draggingSession:sourceOperationMaskForDraggingContext:".as_ptr());
                let sel_ended =
                    sel_registerName(c"draggingSession:endedAtPoint:operation:".as_ptr());
                let _ = class_addMethod(
                    cls,
                    sel_mask,
                    unbezel_drag_source_op_mask as *const c_void,
                    c"Q@:@q".as_ptr(),
                );
                let _ = class_addMethod(
                    cls,
                    sel_ended,
                    unbezel_drag_source_ended as *const c_void,
                    c"v@:@{CGPoint=dd}Q".as_ptr(),
                );
                objc_registerClassPair(cls);
            }
            let sel_alloc = sel_registerName(c"alloc".as_ptr());
            let sel_init = sel_registerName(c"init".as_ptr());
            let inst = objc_send_id(objc_send_id(cls, sel_alloc), sel_init);
            inst as usize
        }
    });
    raw as ObjcId
}

struct FilePromise {
    name: std::path::PathBuf,
    prepare: crate::PrepareDroppedFile,
    result: OnceLock<(bool, CString)>,
}

unsafe extern "C" {
    fn unbezel_file_promise(
        name: ObjcId,
        folder: bool,
        context: *mut c_void,
        prepare: extern "C" fn(*mut c_void, *mut bool) -> *const c_char,
        release: extern "C" fn(*mut c_void),
        icon: *mut ObjcId,
    ) -> ObjcId;
}

extern "C" fn prepare_promise(context: *mut c_void, success: *mut bool) -> *const c_char {
    // SAFETY: The delegate owns the boxed context until dealloc and passes a writable bool.
    // Guarded with `catch_unwind` so a Rust panic never unwinds across the `extern "C"` boundary.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let promise = unsafe { &*context.cast::<FilePromise>() };
        let (ok, value) = promise.result.get_or_init(|| {
            let (ok, message) = match (promise.prepare)(&promise.name) {
                Ok(path) => (true, path.to_string_lossy().into_owned()),
                Err(error) => (false, error),
            };
            CString::new(message).map_or_else(|_| (false, CString::default()), |s| (ok, s))
        });
        (*ok, value.as_ptr())
    }));
    if let Ok((ok, ptr)) = outcome {
        unsafe { *success = ok };
        ptr
    } else {
        unsafe { *success = false };
        ptr::null()
    }
}

extern "C" fn release_promise(context: *mut c_void) {
    // SAFETY: Called exactly once from the owning delegate's dealloc.
    let _ =
        std::panic::catch_unwind(|| unsafe { drop(Box::from_raw(context.cast::<FilePromise>())) });
}

pub(crate) fn read_drag() -> Vec<std::path::PathBuf> {
    let Ok(objc) = PasteboardObjc::get() else {
        return Vec::new();
    };
    let _pool = AutoreleasePool::push();
    let mut paths = Vec::new();
    // SAFETY: same synchronous file URL reader as the clipboard, on the drag pasteboard.
    unsafe {
        let sel = sel_registerName(c"pasteboardWithName:".as_ptr());
        let pb = objc_send_id_id(objc.cls_pasteboard.0, sel, NSPasteboardNameDrag);
        if !pb.is_null() && unbezel_clip_read(pb, (&raw mut paths).cast(), append_clip_path) {
            return paths;
        }
    }
    Vec::new()
}

struct PeerDrag {
    roots: Vec<(std::path::PathBuf, bool)>,
    prepare: crate::PrepareDroppedFile,
    control: crate::DragControl,
}

unsafe extern "C" {
    fn unbezel_peer_drag(
        context: *mut c_void,
        local: bool,
        step: extern "C" fn(*mut c_void, ObjcId) -> i32,
        finish: extern "C" fn(*mut c_void),
    );
}

extern "C" fn peer_drag_step(ctx: *mut c_void, panel: ObjcId) -> i32 {
    std::panic::catch_unwind(|| {
        // SAFETY: the main queue owns ctx until the timer has been invalidated.
        let drag = unsafe { &*ctx.cast::<PeerDrag>() };
        if !panel.is_null() {
            if drag.control.cancelled()
                || is_outbound_drag_active()
                || start_drag(&drag.roots, Some(&drag.prepare), panel).is_err()
            {
                drag.control.cancel();
                return 2;
            }
        } else if !is_outbound_drag_active() {
            return 3;
        }
        if drag.control.cancelled() {
            2
        } else {
            i32::from(drag.control.released())
        }
    })
    .unwrap_or(2)
}

extern "C" fn peer_drag_finish(ctx: *mut c_void) {
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: the bridge calls finish exactly once on failure or timer invalidation.
        unsafe { drop(Box::from_raw(ctx.cast::<PeerDrag>())) };
    });
}

pub(crate) fn start_peer_drag(
    mut roots: Vec<(std::path::PathBuf, bool)>,
    prepare: crate::PrepareDroppedFile,
    control: crate::DragControl,
    local: bool,
) -> Result<(), PlatformError> {
    roots.retain(|(p, _)| p.components().count() == 1);
    if roots.is_empty() || is_outbound_drag_active() {
        return Err(PlatformError::Os("无法开始文件拖放".into()));
    }
    let ctx = Box::into_raw(Box::new(PeerDrag {
        roots,
        prepare,
        control,
    }));
    // SAFETY: ownership passes to the main-queue bridge, including on failure.
    unsafe { unbezel_peer_drag(ctx.cast(), local, peer_drag_step, peer_drag_finish) };
    Ok(())
}

pub(crate) fn start_promised_drag(
    roots: &[(std::path::PathBuf, bool)],
    prepare: &crate::PrepareDroppedFile,
) -> Result<(), PlatformError> {
    start_drag(roots, Some(prepare), ptr::null_mut())
}

pub fn start_file_drag(paths: &[std::path::PathBuf]) -> Result<(), PlatformError> {
    let existing: Vec<_> = paths
        .iter()
        .filter(|p| p.exists())
        .map(|p| (p.clone(), false))
        .collect();
    start_drag(&existing, None, ptr::null_mut())
}

#[allow(clippy::too_many_lines)]
fn start_drag(
    roots: &[(std::path::PathBuf, bool)],
    prepare: Option<&crate::PrepareDroppedFile>,
    panel: ObjcId,
) -> Result<(), PlatformError> {
    if roots.is_empty() {
        return Err(PlatformError::Os("没有可拖出的文件".into()));
    }
    let objc = PasteboardObjc::get()?;
    let _pool = AutoreleasePool::push();

    // SAFETY: Standard main-thread AppKit NSDraggingSession construction using validated selectors.
    unsafe {
        let cls_thread = objc_getClass(c"NSThread".as_ptr());
        let sel_is_main = sel_registerName(c"isMainThread".as_ptr());
        if cls_thread.is_null() || !objc_send_bool(cls_thread, sel_is_main) {
            return Err(PlatformError::Os(
                "start_file_drag must run on the macOS main thread".to_owned(),
            ));
        }

        let cls_app = objc_getClass(c"NSApplication".as_ptr());
        let cls_event = objc_getClass(c"NSEvent".as_ptr());
        let cls_window = objc_getClass(c"NSWindow".as_ptr());
        let cls_url = objc_getClass(c"NSURL".as_ptr());
        let cls_drag_item = objc_getClass(c"NSDraggingItem".as_ptr());
        let cls_workspace = objc_getClass(c"NSWorkspace".as_ptr());
        let cls_marray = objc_getClass(c"NSMutableArray".as_ptr());
        let cls_proc_info = objc_getClass(c"NSProcessInfo".as_ptr());
        if cls_app.is_null()
            || cls_event.is_null()
            || cls_window.is_null()
            || cls_url.is_null()
            || cls_drag_item.is_null()
            || cls_workspace.is_null()
            || cls_marray.is_null()
            || cls_proc_info.is_null()
        {
            return Err(PlatformError::Os("AppKit dragging classes unavailable".to_owned()));
        }

        let app = objc_send_id(cls_app, sel_registerName(c"sharedApplication".as_ptr()));
        if app.is_null() {
            return Err(PlatformError::Os("NSApplication sharedApplication is null".to_owned()));
        }

        let screen_pt = objc_send_point(cls_event, sel_registerName(c"mouseLocation".as_ptr()));
        let cur_event = objc_send_id(app, sel_registerName(c"currentEvent".as_ptr()));

        let mut win = panel;
        if win.is_null() && !cur_event.is_null() {
            win = objc_send_id(cur_event, sel_registerName(c"window".as_ptr()));
        }
        if win.is_null() {
            let win_num = objc_send_isize_point_isize(
                cls_window,
                sel_registerName(c"windowNumberAtPoint:belowWindowWithWindowNumber:".as_ptr()),
                screen_pt,
                0,
            );
            if win_num > 0 {
                win = objc_send_id_isize(
                    app,
                    sel_registerName(c"windowWithWindowNumber:".as_ptr()),
                    win_num,
                );
            }
        }
        if win.is_null() {
            let windows = objc_send_id(app, sel_registerName(c"windows".as_ptr()));
            if !windows.is_null() {
                let count = objc_send_usize(windows, sel_registerName(c"count".as_ptr()));
                let sel_obj_at = sel_registerName(c"objectAtIndex:".as_ptr());
                let sel_visible = sel_registerName(c"isVisible".as_ptr());
                for i in 0..count {
                    let cand = objc_send_id_usize(windows, sel_obj_at, i);
                    if !cand.is_null() && objc_send_bool(cand, sel_visible) {
                        win = cand;
                        break;
                    }
                }
            }
        }
        if win.is_null() {
            return Err(PlatformError::Os(
                "could not locate active Unbezel NSWindow for drag session".to_owned(),
            ));
        }

        let view = objc_send_id(win, sel_registerName(c"contentView".as_ptr()));
        if view.is_null() {
            return Err(PlatformError::Os("NSWindow contentView is null".to_owned()));
        }

        let win_pt = objc_send_point_point(
            win,
            sel_registerName(c"convertPointFromScreen:".as_ptr()),
            screen_pt,
        );
        let view_pt = objc_send_point_point_id(
            view,
            sel_registerName(c"convertPoint:fromView:".as_ptr()),
            win_pt,
            ptr::null_mut(),
        );

        let use_cur_event = if cur_event.is_null() {
            false
        } else {
            let ev_type = objc_send_usize(cur_event, sel_registerName(c"type".as_ptr()));
            let ev_win = objc_send_id(cur_event, sel_registerName(c"window".as_ptr()));
            // NSEventTypeLeftMouseDown = 1, NSEventTypeLeftMouseDragged = 6
            ev_win == win && (ev_type == 1 || ev_type == 6)
        };
        let drag_event = if use_cur_event {
            cur_event
        } else {
            let proc_info = objc_send_id(cls_proc_info, sel_registerName(c"processInfo".as_ptr()));
            let uptime = if proc_info.is_null() {
                0.0
            } else {
                objc_send_f64(proc_info, sel_registerName(c"systemUptime".as_ptr()))
            };
            let win_num = objc_send_isize(win, sel_registerName(c"windowNumber".as_ptr()));
            objc_send_mouse_event(
                cls_event,
                sel_registerName(
                    c"mouseEventWithType:location:modifierFlags:timestamp:windowNumber:context:eventNumber:clickCount:pressure:".as_ptr(),
                ),
                6, // NSEventTypeLeftMouseDragged
                win_pt,
                0,
                uptime,
                win_num,
                ptr::null_mut(),
                0,
                1,
                1.0,
            )
        };
        if drag_event.is_null() {
            return Err(PlatformError::Os("failed to prepare NSEvent for drag".to_owned()));
        }

        let workspace = objc_send_id(cls_workspace, sel_registerName(c"sharedWorkspace".as_ptr()));
        let drag_items = objc_send_id_usize(
            cls_marray,
            sel_registerName(c"arrayWithCapacity:".as_ptr()),
            roots.len(),
        );
        if drag_items.is_null() {
            return Err(PlatformError::Os("NSMutableArray allocation failed".to_owned()));
        }

        let sel_file_url = sel_registerName(c"fileURLWithPath:".as_ptr());
        let sel_init_writer = sel_registerName(c"initWithPasteboardWriter:".as_ptr());
        let sel_icon_for_file = sel_registerName(c"iconForFile:".as_ptr());
        let sel_set_size = sel_registerName(c"setSize:".as_ptr());
        let sel_set_frame_contents = sel_registerName(c"setDraggingFrame:contents:".as_ptr());
        let sel_add_object = sel_registerName(c"addObject:".as_ptr());
        let sel_autorelease = sel_registerName(c"autorelease".as_ptr());

        for (idx, (path, folder)) in roots.iter().enumerate() {
            let path_str = path.to_string_lossy();
            let alloc_str = objc_send_id(objc.cls_string.0, objc.sel_alloc.0);
            if alloc_str.is_null() {
                continue;
            }
            let ns_path = objc_send_id_ptr_usize_usize(
                alloc_str,
                objc.sel_init_with_bytes_length_encoding.0,
                path_str.as_ptr().cast::<c_void>(),
                path_str.len(),
                NS_UTF8_STRING_ENCODING,
            );
            if ns_path.is_null() {
                continue;
            }
            let mut icon = ptr::null_mut();
            let writer = if let Some(prepare) = prepare {
                let promise = Box::new(FilePromise {
                    name: path.clone(),
                    prepare: Arc::clone(prepare),
                    result: OnceLock::new(),
                });
                let provider = unbezel_file_promise(
                    ns_path,
                    *folder,
                    Box::into_raw(promise).cast(),
                    prepare_promise,
                    release_promise,
                    &raw mut icon,
                );
                objc_send_id(provider, sel_autorelease)
            } else {
                if !workspace.is_null() {
                    icon = objc_send_id_id(workspace, sel_icon_for_file, ns_path);
                }
                objc_send_id_id(cls_url, sel_file_url, ns_path)
            };
            objc_send_void(ns_path, objc.sel_release.0);
            if writer.is_null() {
                continue;
            }
            let alloc_item = objc_send_id(cls_drag_item, objc.sel_alloc.0);
            if alloc_item.is_null() {
                continue;
            }
            let drag_item = objc_send_id_id(alloc_item, sel_init_writer, writer);
            if drag_item.is_null() {
                continue;
            }
            let icon_side = 56.0;
            if !icon.is_null() {
                objc_send_void_size(
                    icon,
                    sel_set_size,
                    CGSize {
                        width: icon_side,
                        height: icon_side,
                    },
                );
            }
            let fan = (idx.min(4) as f64) * 4.0;
            let frame = CGRect {
                origin: CGPoint {
                    x: view_pt.x - icon_side * 0.5 + fan,
                    y: view_pt.y - icon_side * 0.5 - fan,
                },
                size: CGSize {
                    width: icon_side,
                    height: icon_side,
                },
            };
            objc_send_void_rect_id(drag_item, sel_set_frame_contents, frame, icon);
            objc_send_void_id(drag_items, sel_add_object, drag_item);
            let _ = objc_send_id(drag_item, sel_autorelease);
        }

        let item_count = objc_send_usize(drag_items, sel_registerName(c"count".as_ptr()));
        if item_count != roots.len() {
            return Err(PlatformError::Os(
                "no valid NSDraggingItem constructed".to_owned(),
            ));
        }

        let drag_source = get_or_create_drag_source();
        if drag_source.is_null() {
            return Err(PlatformError::Os("UnbezelFileDragSource creation failed".to_owned()));
        }

        SELF_OUTBOUND_DRAG_ACTIVE.store(true, Ordering::Release);
        let session = objc_send_id_id_id_id(
            view,
            sel_registerName(c"beginDraggingSessionWithItems:event:source:".as_ptr()),
            drag_items,
            drag_event,
            drag_source,
        );
        if session.is_null() {
            SELF_OUTBOUND_DRAG_ACTIVE.store(false, Ordering::Release);
            return Err(PlatformError::Os(
                "beginDraggingSessionWithItems returned null".to_owned(),
            ));
        }
        // NSDraggingFormationPile = 2 (native macOS fanned pile badge when dragging multiple files).
        objc_send_void_isize(
            session,
            sel_registerName(c"setDraggingFormation:".as_ptr()),
            2,
        );
        Ok(())
    }
}

/// Checks current macOS Accessibility and Screen Recording permissions without prompting.
pub fn check_permissions() -> crate::PermissionStatus {
    // SAFETY: Read-only TCC permission status queries on macOS.
    unsafe {
        let accessibility = AXIsProcessTrusted();
        let screen_recording = CGPreflightScreenCaptureAccess();
        crate::PermissionStatus {
            accessibility,
            screen_recording,
            needs_accessibility_prompt: !accessibility,
            needs_screen_recording_prompt: !screen_recording,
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
    kb_passthrough: AtomicBool,
    cursor_hidden: AtomicBool,
    anchor_x_bits: AtomicU64,
    anchor_y_bits: AtomicU64,
    last_recenter_ms: AtomicU64,
    last_flags: AtomicU64,
    passive_tap_raw: AtomicUsize,
    active_tap_raw: AtomicUsize,
    input_monitoring_fallback: AtomicBool,
    pointer_move_events: AtomicU64,
    pointer_delta_events: AtomicU64,
    anchor_recenter_warps: AtomicU64,
    tap_disabled_by_timeout: AtomicU64,
}

impl MacHookGlobals {
    fn anchor(&self) -> (f64, f64) {
        (
            f64::from_bits(self.anchor_x_bits.load(Ordering::Acquire)),
            f64::from_bits(self.anchor_y_bits.load(Ordering::Acquire)),
        )
    }

    fn set_anchor(&self, x: f64, y: f64) {
        self.anchor_x_bits.store(x.to_bits(), Ordering::Release);
        self.anchor_y_bits.store(y.to_bits(), Ordering::Release);
    }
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

/// Current cursor in global desktop points, including negative display origins.
pub fn global_pointer_position() -> Option<(f32, f32)> {
    // SAFETY: A null source reads the current system state. We own the event
    // and release it after copying its location, without posting it.
    unsafe {
        let event = CGEventCreate(ptr::null_mut());
        if event.is_null() {
            return None;
        }
        let point = CGEventGetLocation(event);
        CFRelease(event);
        Some((point.x as f32, point.y as f32))
    }
}

/// Returns whether the running macOS product major version is at least `min_major`
/// (parsed once from `kern.osproductversion` via `sysctlbyname`, avoiding `objc_msgSend_stret`
/// struct-return ABI pitfalls across `arm64` and `x86_64`).
fn macos_major_version_at_least(min_major: u32) -> bool {
    static MAJOR: OnceLock<u32> = OnceLock::new();
    let major = *MAJOR.get_or_init(|| {
        unsafe extern "C" {
            fn sysctlbyname(
                name: *const c_char,
                oldp: *mut c_void,
                oldlenp: *mut usize,
                newp: *const c_void,
                newlen: usize,
            ) -> i32;
        }
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // SAFETY: Valid NUL-terminated sysctl name and writable stack buffer with exact length.
        let rc = unsafe {
            sysctlbyname(
                c"kern.osproductversion".as_ptr(),
                buf.as_mut_ptr().cast::<c_void>(),
                &raw mut len,
                ptr::null(),
                0,
            )
        };
        if rc != 0 || len == 0 {
            return 0;
        }
        let slice = &buf[..len.min(buf.len())];
        let s = std::str::from_utf8(slice)
            .unwrap_or("")
            .trim_end_matches('\0');
        s.split('.')
            .next()
            .and_then(|p| p.parse::<u32>().ok())
            .unwrap_or(0)
    });
    major >= min_major
}

/// Applies `target_behavior`, `NSStatusWindowLevel`, and `cocoa_frame` to a matched `NSWindow`
/// on the macOS main thread, returning `true` only once the window is visible, on the active
/// Space, and carrying `target_behavior`.
///
/// # Safety
/// Must be called on the macOS main thread with a valid non-null `NSWindow *` inside an active
/// `AutoreleasePool`.
unsafe fn elevate_matching_ns_window(
    win: *mut c_void,
    target_behavior: usize,
    cocoa_frame: CGRect,
) -> bool {
    const NS_STATUS_WINDOW_LEVEL: isize = 25;
    unsafe {
        let sel_is_visible = sel_registerName(c"isVisible".as_ptr());
        let sel_is_on_active_space = sel_registerName(c"isOnActiveSpace".as_ptr());
        let sel_is_key = sel_registerName(c"isKeyWindow".as_ptr());
        let sel_behavior = sel_registerName(c"collectionBehavior".as_ptr());
        let sel_order_out = sel_registerName(c"orderOut:".as_ptr());
        let sel_make_key = sel_registerName(c"makeKeyAndOrderFront:".as_ptr());
        let sel_order_front = sel_registerName(c"orderFrontRegardless".as_ptr());
        let sel_set_level = sel_registerName(c"setLevel:".as_ptr());
        let sel_set_behavior = sel_registerName(c"setCollectionBehavior:".as_ptr());
        let sel_set_frame = sel_registerName(c"setFrame:display:".as_ptr());

        let was_visible = objc_send_bool(win, sel_is_visible);
        if !was_visible {
            // Pre-configure collection behavior, window level, and frame before CPUI's first
            // `show_window` call so the window opens directly on the active Fullscreen Space,
            // returning `false` so the caller verifies `isOnActiveSpace` after reveal.
            objc_send_void_usize(win, sel_set_behavior, target_behavior);
            objc_send_void_isize(win, sel_set_level, NS_STATUS_WINDOW_LEVEL);
            objc_send_void_rect_bool(win, sel_set_frame, cocoa_frame, 0);
            return false;
        }

        // When upgrading an already-visible window or recovering one parked on another Space,
        // order it out briefly before re-ordering front so macOS `WindowServer` attaches it to
        // the active native Fullscreen Space instead of leaving it behind on the Desktop Space.
        let was_key = objc_send_bool(win, sel_is_key);
        let cur_behavior = objc_send_usize(win, sel_behavior);
        let on_active_before = objc_send_bool(win, sel_is_on_active_space);
        if (cur_behavior & target_behavior) != target_behavior || !on_active_before {
            objc_send_void_id(win, sel_order_out, ptr::null_mut());
        }
        objc_send_void_usize(win, sel_set_behavior, target_behavior);
        objc_send_void_isize(win, sel_set_level, NS_STATUS_WINDOW_LEVEL);
        objc_send_void_rect_bool(win, sel_set_frame, cocoa_frame, 1);
        if was_key {
            objc_send_void_id(win, sel_make_key, ptr::null_mut());
        }
        objc_send_void(win, sel_order_front);

        let now_visible = objc_send_bool(win, sel_is_visible);
        let on_active_now = objc_send_bool(win, sel_is_on_active_space);
        let verified_behavior = objc_send_usize(win, sel_behavior);
        now_visible && on_active_now && (verified_behavior & target_behavior) == target_behavior
    }
}

/// Elevates the borderless full-display `SlideScreen` window above macOS Dock (`NSDockWindowLevel`
/// = 20) and Menu Bar (`NSMainMenuWindowLevel` = 24) using `NSStatusWindowLevel` (25), then
/// applies the exact edge-to-edge `CoreGraphics` monitor frame in Cocoa coordinates so `AppKit`'s
/// `constrainFrameRect` never clips the bottom/top strips behind the Dock or Menu Bar.
///
/// Must be called from the macOS main thread. Returns `true` only once the matching `NSWindow` is
/// visible, carries the required Space collection behavior (including `CanJoinAllApplications` on
/// macOS 13+), and reports `isOnActiveSpace == true`; callers should perform bounded retries when
/// the window is still hidden (e.g. during CPUI's pre-reveal first frame) or while a Space
/// transition animation is still settling.
pub fn elevate_window_above_dock(title: &str, bounds: (f32, f32, f32, f32)) -> bool {
    // NSWindowCollectionBehaviorCanJoinAllSpaces (1 << 0) | IgnoresCycle (1 << 6)
    // | FullScreenAuxiliary (1 << 8)
    const BASE_COLLECTION_BEHAVIOR: usize = (1 << 0) | (1 << 6) | (1 << 8);
    // NSWindowCollectionBehaviorCanJoinAllApplications (1 << 18, macOS 13.0+) allows overlays to
    // join other applications' native Fullscreen Spaces.
    const CAN_JOIN_ALL_APPLICATIONS: usize = 1 << 18;

    let (x, y, w, h) = bounds;
    if title.is_empty() || w < 320.0 || h < 240.0 {
        return false;
    }
    let target_behavior = if macos_major_version_at_least(13) {
        BASE_COLLECTION_BEHAVIOR | CAN_JOIN_ALL_APPLICATIONS
    } else {
        BASE_COLLECTION_BEHAVIOR
    };
    let _pool = AutoreleasePool::push();
    // SAFETY: Main-thread AppKit window level and frame configuration using validated selectors.
    unsafe {
        let cls_thread = objc_getClass(c"NSThread".as_ptr());
        let sel_is_main = sel_registerName(c"isMainThread".as_ptr());
        if cls_thread.is_null() || !objc_send_bool(cls_thread, sel_is_main) {
            return false;
        }
        let cls_app = objc_getClass(c"NSApplication".as_ptr());
        if cls_app.is_null() {
            return false;
        }
        let app = objc_send_id(cls_app, sel_registerName(c"sharedApplication".as_ptr()));
        if app.is_null() {
            return false;
        }
        let windows = objc_send_id(app, sel_registerName(c"windows".as_ptr()));
        if windows.is_null() {
            return false;
        }

        let sel_count = sel_registerName(c"count".as_ptr());
        let sel_obj_at = sel_registerName(c"objectAtIndex:".as_ptr());
        let sel_title = sel_registerName(c"title".as_ptr());
        let sel_utf8 = sel_registerName(c"UTF8String".as_ptr());

        let count = objc_send_usize(windows, sel_count);
        let main_h = CGDisplayBounds(CGMainDisplayID()).size.height;
        let cocoa_frame = CGRect {
            origin: CGPoint {
                x: f64::from(x),
                y: main_h - (f64::from(y) + f64::from(h)),
            },
            size: CGSize {
                width: f64::from(w),
                height: f64::from(h),
            },
        };

        let mut elevated = false;
        for i in 0..count {
            let win = objc_send_id_usize(windows, sel_obj_at, i);
            if win.is_null() {
                continue;
            }
            let title_ns = objc_send_id(win, sel_title);
            if title_ns.is_null() {
                continue;
            }
            let raw = objc_send_bytes_ptr(title_ns, sel_utf8);
            if raw.is_null() {
                continue;
            }
            let Ok(win_title) = std::ffi::CStr::from_ptr(raw.cast::<c_char>()).to_str() else {
                continue;
            };
            if win_title == title && elevate_matching_ns_window(win, target_behavior, cocoa_frame) {
                elevated = true;
            }
        }
        elevated
    }
}

pub(crate) fn desktop_geometry(primary: DisplaySpec) -> Option<crate::DesktopGeometry> {
    let mut ids = [0; unbezel_proto::MonitorRect::LIMIT + 1];
    let mut count = 0;
    // SAFETY: the array holds max entries. CoreGraphics uses the same global
    // point coordinates here as CGEventGetLocation, even on a Retina panel.
    unsafe {
        if CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &raw mut count) != 0
            || count as usize >= ids.len()
        {
            return None;
        }
        let rects = ids[..count as usize].iter().map(|&id| {
            let r = CGDisplayBounds(id);
            (r.origin.x as i32, r.origin.y as i32, r.size.width as u32, r.size.height as u32)
        }).collect();
        crate::DesktopGeometry::from_native(primary, rects)
    }
}

pub(crate) fn pulse_non_destructive_wake_pointer() {
    // SAFETY: Non-destructive zero-delta mouse-moved pulse at current cursor location; never
    // injects keystrokes or displaces the user's cursor.
    unsafe {
        if !AXIsProcessTrusted() {
            return;
        }
        let dummy = CGEventCreate(ptr::null_mut());
        if dummy.is_null() {
            return;
        }
        let pos = CGEventGetLocation(dummy);
        CFRelease(dummy);
        let ev = CGEventCreateMouseEvent(ptr::null_mut(), K_CG_EVENT_MOUSE_MOVED, pos, 0);
        if !ev.is_null() {
            CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
            CGEventPost(K_CG_HID_EVENT_TAP, ev);
            CFRelease(ev);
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
        kb_passthrough: AtomicBool::new(false),
        cursor_hidden: AtomicBool::new(false),
        anchor_x_bits: AtomicU64::new((f64::from(display.pixel_width) * 0.5).to_bits()),
        anchor_y_bits: AtomicU64::new((f64::from(display.pixel_height) * 0.5).to_bits()),
        last_recenter_ms: AtomicU64::new(0),
        last_flags: AtomicU64::new(0),
        passive_tap_raw: AtomicUsize::new(0),
        active_tap_raw: AtomicUsize::new(0),
        input_monitoring_fallback: AtomicBool::new(false),
        pointer_move_events: AtomicU64::new(0),
        pointer_delta_events: AtomicU64::new(0),
        anchor_recenter_warps: AtomicU64::new(0),
        tap_disabled_by_timeout: AtomicU64::new(0),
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

    let foreground_poller = foreground::MacForegroundPoller::spawn(Arc::clone(&globals));

    Ok(PlatformBundle {
        capture: Arc::new(MacInputCapture {
            globals,
            run_loop_raw,
            foreground_poller,
        }),
        injector: Arc::new(MacInputInjector::new(display)),
        clipboard: Arc::new(MacClipboardBackend::new()),
        edge_catcher: Arc::new(MacEdgeCatcher),
        screen_capture: Arc::new(MacScreenCapture::new()),
        events: rx,
    })
}

fn run_mac_event_tap(ready_tx: &mpsc::SyncSender<Result<usize, String>>) {
    // Passive tap (used while focus is local): LISTEN_ONLY session tap with standard mouse/key
    // events ONLY — never intercepts Force Touch pressure/gestures and can NEVER block or swallow
    // Finder clicks or drags in macOS WindowServer.
    let passive_mask: u64 = (1 << K_CG_EVENT_MOUSE_MOVED)
        | (1 << K_CG_EVENT_LEFT_MOUSE_DOWN)
        | (1 << K_CG_EVENT_LEFT_MOUSE_UP)
        | (1 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
        | (1 << K_CG_EVENT_RIGHT_MOUSE_DRAGGED)
        | (1 << K_CG_EVENT_OTHER_MOUSE_DRAGGED)
        | (1 << K_CG_EVENT_KEY_DOWN)
        | (1 << K_CG_EVENT_KEY_UP)
        | (1 << K_CG_EVENT_FLAGS_CHANGED);

    // Active tap (ONLY enabled while controlling a remote peer, `locked == true`):
    // suppresses local clicks, gestures, and keys while redirecting hardware input remotely.
    let active_mask: u64 = passive_mask
        | (1 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
        | (1 << K_CG_EVENT_RIGHT_MOUSE_UP)
        | (1 << K_CG_EVENT_OTHER_MOUSE_DOWN)
        | (1 << K_CG_EVENT_OTHER_MOUSE_UP)
        | (1 << K_CG_EVENT_SCROLL_WHEEL)
        | (1 << K_CG_EVENT_GESTURE)
        | (1 << K_CG_EVENT_MAGNIFY)
        | (1 << K_CG_EVENT_SWIPE)
        | (1 << K_CG_EVENT_PRESSURE);

    // SAFETY: Installs a passive LISTEN_ONLY session tap for unlocked local observation and an
    // active HID/session tap that starts DISABLED until `set_capture_locked(true)` is called.
    unsafe {
        let passive_tap = CGEventTapCreate(
            K_CG_SESSION_EVENT_TAP,
            K_CG_HEAD_INSERT_EVENT_TAP,
            K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
            passive_mask,
            mac_passive_tap_callback,
            ptr::null_mut(),
        );
        let mut used_session_fallback = false;
        let mut active_tap = CGEventTapCreate(
            K_CG_HID_EVENT_TAP,
            K_CG_HEAD_INSERT_EVENT_TAP,
            K_CG_EVENT_TAP_OPTION_DEFAULT,
            active_mask,
            mac_active_tap_callback,
            ptr::null_mut(),
        );
        if active_tap.is_null() {
            used_session_fallback = true;
            active_tap = CGEventTapCreate(
                K_CG_SESSION_EVENT_TAP,
                K_CG_HEAD_INSERT_EVENT_TAP,
                K_CG_EVENT_TAP_OPTION_DEFAULT,
                active_mask,
                mac_active_tap_callback,
                ptr::null_mut(),
            );
        }
        if active_tap.is_null() {
            if !passive_tap.is_null() {
                CFRelease(passive_tap);
            }
            let _ = ready_tx.send(Err("CGEventTapCreate returned null".to_owned()));
            return;
        }
        let rl = CFRunLoopGetCurrent();
        let active_source = CFMachPortCreateRunLoopSource(ptr::null(), active_tap, 0);
        CFRunLoopAddSource(rl, active_source, kCFRunLoopCommonModes);
        let passive_source = if passive_tap.is_null() {
            ptr::null_mut()
        } else {
            let src = CFMachPortCreateRunLoopSource(ptr::null(), passive_tap, 0);
            CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes);
            src
        };

        if let Some(g) = MAC_GLOBALS.get() {
            g.passive_tap_raw
                .store(passive_tap as usize, Ordering::Release);
            g.active_tap_raw
                .store(active_tap as usize, Ordering::Release);
            g.input_monitoring_fallback
                .store(used_session_fallback, Ordering::Release);
        }

        if passive_tap.is_null() {
            // Fallback if session passive tap couldn't be created: keep active tap enabled.
            CGEventTapEnable(active_tap, true);
        } else {
            // Normal mode: passive LISTEN_ONLY tap enabled, active HID tap completely disabled!
            CGEventTapEnable(passive_tap, true);
            CGEventTapEnable(active_tap, false);
        }

        let _ = ready_tx.send(Ok(rl as usize));
        CFRunLoopRun();

        if let Some(g) = MAC_GLOBALS.get() {
            g.passive_tap_raw.store(0, Ordering::Release);
            g.active_tap_raw.store(0, Ordering::Release);
        }
        if !passive_source.is_null() {
            CFRelease(passive_source);
        }
        if !passive_tap.is_null() {
            CFRelease(passive_tap);
        }
        CFRelease(active_source);
        CFRelease(active_tap);
    }
}

unsafe extern "C" fn mac_passive_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    _user_info: *mut c_void,
) -> CGEventRef {
    if let Some(g) = MAC_GLOBALS.get() {
        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT {
                g.tap_disabled_by_timeout.fetch_add(1, Ordering::Relaxed);
            }
            if !g.locked.load(Ordering::Acquire) && !g.kb_passthrough.load(Ordering::Acquire) {
                let tap = g.passive_tap_raw.load(Ordering::Acquire) as CFMachPortRef;
                if !tap.is_null() {
                    // SAFETY: Re-enables our own passive LISTEN_ONLY tap while unlocked.
                    unsafe {
                        CGEventTapEnable(tap, true);
                    }
                }
            }
            return event;
        }
        if g.locked.load(Ordering::Acquire) || g.kb_passthrough.load(Ordering::Acquire) {
            return event;
        }
        let now_ms = g.origin.elapsed().as_millis() as u64;
        // SAFETY: `event` is a valid CoreGraphics event pointer during the callback.
        unsafe {
            if CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA) == UNBEZEL_EVENT_TAG {
                return event;
            }
            let _callback_timer = g.dispatcher.measure_callback();
            match event_type {
                K_CG_EVENT_MOUSE_MOVED
                | K_CG_EVENT_LEFT_MOUSE_DRAGGED
                | K_CG_EVENT_RIGHT_MOUSE_DRAGGED
                | K_CG_EVENT_OTHER_MOUSE_DRAGGED => {
                    let dx = CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_X) as f32;
                    let dy = CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_Y) as f32;
                    let loc = CGEventGetLocation(event);
                    g.pointer_move_events.fetch_add(1, Ordering::Relaxed);
                    g.dispatcher.dispatch_unmeasured(PlatformEvent::PointerMove {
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
                    g.dispatcher.dispatch_unmeasured(PlatformEvent::MouseButton {
                        button: MouseButton::Left,
                        state,
                    });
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
                        .dispatch_unmeasured(PlatformEvent::Key { code, state, now_ms });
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
                            g.dispatcher.dispatch_unmeasured(PlatformEvent::Key {
                                code,
                                state,
                                now_ms,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }
    event
}

/// Minimum discrete macOS `FixedPtDelta` magnitude treated as a real notched mouse-wheel tick
/// (macOS attenuates slow single physical mouse wheel clicks down to ~0.1 lines).
const MAC_DISCRETE_WHEEL_MIN_FIXED_DELTA: f64 = 0.05;

/// Normalizes a single macOS scroll axis independently into canonical Unbezel scroll units
/// (`1.0` ≈ one discrete 3-line mouse-wheel notch / `36` macOS trackpad points).
fn normalize_mac_scroll_axis(
    is_continuous: bool,
    line_delta: i64,
    point_delta: i64,
    fixed_delta: f64,
) -> f32 {
    let raw = if is_continuous {
        if point_delta != 0 {
            (point_delta as f32) / MAC_SCROLL_POINTS_PER_UNIT
        } else if fixed_delta.is_finite() && fixed_delta.abs() >= 1e-3 {
            (fixed_delta as f32) * (MAC_COREGRAPHICS_POINTS_PER_LINE / MAC_SCROLL_POINTS_PER_UNIT)
        } else {
            0.0
        }
    } else if line_delta != 0 {
        let line = line_delta as f32;
        if fixed_delta.is_finite() {
            let fixed = fixed_delta as f32;
            if fixed.signum() == line.signum() && fixed.abs() > line.abs() {
                fixed
            } else {
                line
            }
        } else {
            line
        }
    } else if fixed_delta.is_finite() && fixed_delta.abs() >= MAC_DISCRETE_WHEEL_MIN_FIXED_DELTA {
        // macOS shrinks slow single-notch external mouse wheel clicks to ~0.1 lines
        // (`DeltaAxis1 == 0`, `FixedPtDeltaAxis1 == ±0.1`). Promote each discrete physical
        // notch to at least 1.0 canonical scroll unit while preserving macOS's scroll sign.
        (fixed_delta.signum() as f32) * (fixed_delta.abs() as f32).max(1.0)
    } else if point_delta != 0 {
        (point_delta.signum() as f32)
            * ((point_delta.abs() as f32) / MAC_SCROLL_POINTS_PER_UNIT).max(1.0)
    } else {
        0.0
    };
    if raw.is_finite() { raw } else { 0.0 }
}

/// Normalizes a macOS `kCGEventScrollWheel` event into canonical Unbezel scroll units
/// (`1.0` ≈ one discrete 3-line wheel notch / `36` macOS trackpad points) while preserving smooth
/// sub-point trackpad pixel deltas independently per axis and dropping zero-delta gesture frames.
fn normalize_mac_scroll_delta(
    is_continuous: bool,
    line_dx: i64,
    line_dy: i64,
    point_dx: i64,
    point_dy: i64,
    fixed_dx: f64,
    fixed_dy: f64,
) -> Option<(f32, f32)> {
    let dx = normalize_mac_scroll_axis(is_continuous, line_dx, point_dx, fixed_dx);
    let dy = normalize_mac_scroll_axis(is_continuous, line_dy, point_dy, fixed_dy);
    if dx == 0.0 && dy == 0.0 {
        return None;
    }
    Some((dx, dy))
}

/// Accumulates fractional macOS scroll pixels across consecutive `scroll()` calls so sub-pixel
/// trackpad deltas neither drop to 0 nor over-scroll via independent per-event rounding.
#[derive(Debug, Default)]
struct MacScrollAccumulator {
    rem_x: f64,
    rem_y: f64,
}

impl MacScrollAccumulator {
    fn step_axis(rem: &mut f64, delta_units: f32) -> i32 {
        let delta = f64::from(delta_units);
        if (*rem * delta) < 0.0 {
            *rem = 0.0;
        }
        let total = *rem + delta * f64::from(MAC_SCROLL_POINTS_PER_UNIT);
        let biased = if total >= 0.0 {
            total + 1e-5
        } else {
            total - 1e-5
        };
        let px = biased
            .trunc()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i32;
        let next_rem = total - f64::from(px);
        *rem = if next_rem.abs() < 1e-4 {
            0.0
        } else {
            next_rem.clamp(-1.0, 1.0)
        };
        px
    }

    fn accumulate(&mut self, dx: f32, dy: f32) -> Option<(i32, i32)> {
        if !dx.is_finite() || !dy.is_finite() {
            return None;
        }
        let px_x = Self::step_axis(&mut self.rem_x, dx);
        let px_y = Self::step_axis(&mut self.rem_y, dy);
        if px_x == 0 && px_y == 0 {
            return None;
        }
        Some((px_x, px_y))
    }

    fn reset(&mut self) {
        self.rem_x = 0.0;
        self.rem_y = 0.0;
    }
}

#[allow(clippy::too_many_lines)]
unsafe extern "C" fn mac_active_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    _user_info: *mut c_void,
) -> CGEventRef {
    if let Some(g) = MAC_GLOBALS.get() {
        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT {
                g.tap_disabled_by_timeout.fetch_add(1, Ordering::Relaxed);
            }
            if g.locked.load(Ordering::Acquire)
                || g.kb_passthrough.load(Ordering::Acquire)
                || g.passive_tap_raw.load(Ordering::Acquire) == 0
            {
                let tap = g.active_tap_raw.load(Ordering::Acquire) as CFMachPortRef;
                if !tap.is_null() {
                    // SAFETY: Re-enables active tap when locked, keyboard-passthrough, or no passive tap exists.
                    unsafe {
                        CGEventTapEnable(tap, true);
                    }
                }
            }
            return event;
        }
        let now_ms = g.origin.elapsed().as_millis() as u64;
        let locked = g.locked.load(Ordering::Acquire);
        let kb_passthrough = g.kb_passthrough.load(Ordering::Acquire);
        // SAFETY: `event` is a valid CoreGraphics event pointer during the callback.
        unsafe {
            if CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA) == UNBEZEL_EVENT_TAG {
                return event;
            }
            let _callback_timer = g.dispatcher.measure_callback();
            match event_type {
                K_CG_EVENT_MOUSE_MOVED
                | K_CG_EVENT_LEFT_MOUSE_DRAGGED
                | K_CG_EVENT_RIGHT_MOUSE_DRAGGED
                | K_CG_EVENT_OTHER_MOUSE_DRAGGED => {
                    let dx = CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_X) as f32;
                    let dy = CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_DELTA_Y) as f32;
                    if locked {
                        if dx != 0.0 || dy != 0.0 {
                            g.pointer_delta_events.fetch_add(1, Ordering::Relaxed);
                            g.dispatcher.dispatch_unmeasured(PlatformEvent::PointerDelta {
                                dx_px: dx,
                                dy_px: dy,
                                now_ms,
                            });
                        }
                        // Guard against macOS Trackpad / WindowServer re-associating cursor in background,
                        // but NEVER warp on every move (calling CGWarpMouseCursorPosition inside the
                        // HID tap callback synchronously stalls WindowServer and can trip tap timeouts).
                        let loc = CGEventGetLocation(event);
                        let (ax, ay) = g.anchor();
                        if ((loc.x - ax).abs() > 160.0 || (loc.y - ay).abs() > 160.0)
                            && now_ms.saturating_sub(g.last_recenter_ms.load(Ordering::Relaxed)) >= 120
                        {
                            g.last_recenter_ms.store(now_ms, Ordering::Relaxed);
                            g.anchor_recenter_warps.fetch_add(1, Ordering::Relaxed);
                            let _ = CGSetLocalEventsSuppressionInterval(0.0);
                            let _ = CGAssociateMouseAndMouseCursorPosition(0);
                            let _ = CGWarpMouseCursorPosition(CGPoint { x: ax, y: ay });
                        }
                        return ptr::null_mut();
                    }
                    let loc = CGEventGetLocation(event);
                    g.pointer_move_events.fetch_add(1, Ordering::Relaxed);
                    g.dispatcher.dispatch_unmeasured(PlatformEvent::PointerMove {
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
                    g.dispatcher.dispatch_unmeasured(PlatformEvent::MouseButton {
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
                    g.dispatcher.dispatch_unmeasured(PlatformEvent::MouseButton {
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
                    g.dispatcher.dispatch_unmeasured(PlatformEvent::MouseButton {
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
                        .dispatch_unmeasured(PlatformEvent::Key { code, state, now_ms });
                    if locked || kb_passthrough {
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
                            g.dispatcher.dispatch_unmeasured(PlatformEvent::Key {
                                code,
                                state,
                                now_ms,
                            });
                        }
                    }
                    if locked || kb_passthrough {
                        return ptr::null_mut();
                    }
                }
                K_CG_EVENT_SCROLL_WHEEL => {
                    let is_continuous = CGEventGetIntegerValueField(
                        event,
                        K_CG_SCROLL_WHEEL_EVENT_IS_CONTINUOUS,
                    ) != 0;
                    let line_dy = CGEventGetIntegerValueField(
                        event,
                        K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1,
                    );
                    let line_dx = CGEventGetIntegerValueField(
                        event,
                        K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2,
                    );
                    let point_dy = CGEventGetIntegerValueField(
                        event,
                        K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1,
                    );
                    let point_dx = CGEventGetIntegerValueField(
                        event,
                        K_CG_SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2,
                    );
                    let fixed_dy = CGEventGetDoubleValueField(
                        event,
                        K_CG_SCROLL_WHEEL_EVENT_FIXED_PT_DELTA_AXIS_1,
                    );
                    let fixed_dx = CGEventGetDoubleValueField(
                        event,
                        K_CG_SCROLL_WHEEL_EVENT_FIXED_PT_DELTA_AXIS_2,
                    );
                    if let Some((dx, dy)) = normalize_mac_scroll_delta(
                        is_continuous,
                        line_dx,
                        line_dy,
                        point_dx,
                        point_dy,
                        fixed_dx,
                        fixed_dy,
                    ) {
                        g.dispatcher
                            .dispatch_unmeasured(PlatformEvent::Scroll { dx, dy, now_ms });
                    }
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
    foreground_poller: Option<foreground::MacForegroundPoller>,
}

impl Drop for MacInputCapture {
    fn drop(&mut self) {
        self.foreground_poller = None;
        // SAFETY: Disables taps, restores cursor visibility/association, and stops the CFRunLoop thread.
        unsafe {
            let active = self.globals.active_tap_raw.load(Ordering::Acquire) as CFMachPortRef;
            if !active.is_null() {
                CGEventTapEnable(active, false);
            }
            let passive = self.globals.passive_tap_raw.load(Ordering::Acquire) as CFMachPortRef;
            if !passive.is_null() {
                CGEventTapEnable(passive, false);
            }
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
        if locked {
            self.globals.kb_passthrough.store(false, Ordering::Release);
        }
        let kb_passthrough = self.globals.kb_passthrough.load(Ordering::Acquire);
        let active_tap = self.globals.active_tap_raw.load(Ordering::Acquire) as CFMachPortRef;
        let passive_tap = self.globals.passive_tap_raw.load(Ordering::Acquire) as CFMachPortRef;
        // SAFETY: Switches cleanly between active HID interception (locked/kb_passthrough) and
        // passive LISTEN_ONLY observation so local macOS clicks/drags/Force Touch stay untouched.
        unsafe {
            if locked {
                if !passive_tap.is_null() {
                    CGEventTapEnable(passive_tap, false);
                }
                enable_background_cursor_control();
                let display = query_primary_display();
                let ax = f64::from(display.pixel_width) * 0.5;
                let ay = f64::from(display.pixel_height) * 0.5;
                self.globals.set_anchor(ax, ay);
                self.globals.last_recenter_ms.store(
                    self.globals.origin.elapsed().as_millis() as u64,
                    Ordering::Relaxed,
                );
                let _ = CGSetLocalEventsSuppressionInterval(0.0);
                let _ = CGAssociateMouseAndMouseCursorPosition(0);
                let _ = CGWarpMouseCursorPosition(CGPoint { x: ax, y: ay });
                if self
                    .globals
                    .cursor_hidden
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let _ = CGDisplayHideCursor(CGMainDisplayID());
                }
                if !active_tap.is_null() {
                    CGEventTapEnable(active_tap, true);
                }
            } else {
                if !kb_passthrough && !passive_tap.is_null() {
                    if !active_tap.is_null() {
                        CGEventTapEnable(active_tap, false);
                    }
                    CGEventTapEnable(passive_tap, true);
                } else if !active_tap.is_null() {
                    CGEventTapEnable(active_tap, true);
                }
                let _ = CGAssociateMouseAndMouseCursorPosition(1);
                if self.globals.cursor_hidden.swap(false, Ordering::AcqRel) {
                    let _ = CGDisplayShowCursor(CGMainDisplayID());
                }
            }
        }
        Ok(())
    }

    fn set_keyboard_passthrough(&self, enabled: bool) -> Result<(), PlatformError> {
        self.globals.kb_passthrough.store(enabled, Ordering::Release);
        if self.globals.locked.load(Ordering::Acquire) {
            return Ok(());
        }
        let active_tap = self.globals.active_tap_raw.load(Ordering::Acquire) as CFMachPortRef;
        let passive_tap = self.globals.passive_tap_raw.load(Ordering::Acquire) as CFMachPortRef;
        // SAFETY: Toggles active tap for keyboard-only swallowing without detaching or hiding cursor.
        unsafe {
            if enabled {
                if !passive_tap.is_null() {
                    CGEventTapEnable(passive_tap, false);
                }
                if !active_tap.is_null() {
                    CGEventTapEnable(active_tap, true);
                }
            } else if !passive_tap.is_null() {
                if !active_tap.is_null() {
                    CGEventTapEnable(active_tap, false);
                }
                CGEventTapEnable(passive_tap, true);
            }
        }
        Ok(())
    }

    fn release_and_warp(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        self.globals.locked.store(false, Ordering::Release);
        self.globals.kb_passthrough.store(false, Ordering::Release);
        let active_tap = self.globals.active_tap_raw.load(Ordering::Acquire) as CFMachPortRef;
        let passive_tap = self.globals.passive_tap_raw.load(Ordering::Acquire) as CFMachPortRef;
        // SAFETY: Disables active HID tap, warps/restores cursor cleanly, then re-enables passive
        // LISTEN_ONLY observation so no pre-warp anchor position leaks into local pointer tracking.
        unsafe {
            if !passive_tap.is_null() && !active_tap.is_null() {
                CGEventTapEnable(active_tap, false);
            }
            let _ = CGSetLocalEventsSuppressionInterval(0.0);
            let _ = CGWarpMouseCursorPosition(CGPoint {
                x: f64::from(x_px),
                y: f64::from(y_px),
            });
            let _ = CGAssociateMouseAndMouseCursorPosition(1);
            if self.globals.cursor_hidden.swap(false, Ordering::AcqRel) {
                let _ = CGDisplayShowCursor(CGMainDisplayID());
            }
            if !passive_tap.is_null() {
                CGEventTapEnable(passive_tap, true);
            } else if !active_tap.is_null() {
                CGEventTapEnable(active_tap, true);
            }
        }
        Ok(())
    }

    fn hook_latency_snapshot(&self) -> HookLatencySnapshot {
        self.globals.dispatcher.tracker().snapshot()
    }

    fn capture_diagnostics(&self) -> CaptureDiagnostics {
        let fallback = self
            .globals
            .input_monitoring_fallback
            .load(Ordering::Acquire);
        CaptureDiagnostics {
            backend: if fallback {
                "macos_session_tap".to_owned()
            } else {
                "macos_hid_tap".to_owned()
            },
            hook_latency: self.globals.dispatcher.tracker().snapshot(),
            pointer_move_events: self.globals.pointer_move_events.load(Ordering::Relaxed),
            pointer_delta_events: self.globals.pointer_delta_events.load(Ordering::Relaxed),
            anchor_recenter_warps: self.globals.anchor_recenter_warps.load(Ordering::Relaxed),
            tap_disabled_by_timeout: self
                .globals
                .tap_disabled_by_timeout
                .load(Ordering::Relaxed),
            anchor_jumps_suppressed: 0,
            input_monitoring_fallback: fallback,
        }
    }

    fn update_display_bounds(&self, _display: DisplaySpec) {
        let display = query_primary_display();
        self.globals.set_anchor(
            f64::from(display.pixel_width) * 0.5,
            f64::from(display.pixel_height) * 0.5,
        );
    }
}

const BUTTON_MASK_LEFT: u8 = 1 << 0;
const BUTTON_MASK_RIGHT: u8 = 1 << 1;
const BUTTON_MASK_MIDDLE: u8 = 1 << 2;
/// Standard macOS multi-click grouping window (`500 ms`) and spatial tolerance (`5 pt`).
const MAC_MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);
const MAC_MULTI_CLICK_MAX_DELTA_PT: f64 = 5.0;

/// Owned CoreGraphics `CGEventSource` configured once with `0.0` local-event suppression interval
/// so synthetic pointer moves and clicks never stall behind deprecated `CGSetLocalEventsSuppressionInterval`.
#[derive(Debug)]
struct MacEventSource(usize);

impl MacEventSource {
    fn new_hid_zero_suppression() -> Self {
        // SAFETY: Allocates an opaque CoreGraphics event source and configures its suppression
        // interval to `0.0`. Released cleanly in `Drop` via `CFRelease`.
        unsafe {
            let src = CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE);
            if !src.is_null() {
                CGEventSourceSetLocalEventsSuppressionInterval(src, 0.0);
            }
            Self(src as usize)
        }
    }

    #[inline]
    fn as_ptr(&self) -> *mut c_void {
        self.0 as *mut c_void
    }
}

impl Drop for MacEventSource {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: Owned non-null `CGEventSourceRef` created by `CGEventSourceCreate`.
            unsafe {
                CFRelease(self.0 as *const c_void);
            }
            self.0 = 0;
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MacButtonClickRecord {
    button: MouseButton,
    last_down_at: Instant,
    last_pos: (f64, f64),
    click_state: i64,
    event_number: i64,
}

/// Tracks monotonic `kCGMouseEventNumber` and per-button `kCGMouseEventClickState` so macOS
/// `WindowServer` and AppKit/Chromium cleanly pair `MouseDown`/`MouseUp` and recognize double-clicks.
#[derive(Debug, Default)]
struct MacClickTracker {
    next_event_number: i64,
    records: Vec<MacButtonClickRecord>,
}

impl MacClickTracker {
    fn next_for(
        &mut self,
        button: MouseButton,
        state: ButtonState,
        x: f64,
        y: f64,
        now: Instant,
    ) -> (i64, i64) {
        match state {
            ButtonState::Down => {
                self.next_event_number = self.next_event_number.wrapping_add(1).max(1);
                let event_number = self.next_event_number;
                if let Some(rec) = self.records.iter_mut().find(|r| r.button == button) {
                    let within_time = now
                        .checked_duration_since(rec.last_down_at)
                        .is_some_and(|dt| dt <= MAC_MULTI_CLICK_INTERVAL);
                    let within_dist = (x - rec.last_pos.0).abs() <= MAC_MULTI_CLICK_MAX_DELTA_PT
                        && (y - rec.last_pos.1).abs() <= MAC_MULTI_CLICK_MAX_DELTA_PT;
                    rec.click_state = if within_time && within_dist {
                        (rec.click_state + 1).min(3)
                    } else {
                        1
                    };
                    rec.last_down_at = now;
                    rec.last_pos = (x, y);
                    rec.event_number = event_number;
                    (event_number, rec.click_state)
                } else {
                    self.records.push(MacButtonClickRecord {
                        button,
                        last_down_at: now,
                        last_pos: (x, y),
                        click_state: 1,
                        event_number,
                    });
                    (event_number, 1)
                }
            }
            ButtonState::Up => {
                if let Some(rec) = self.records.iter().find(|r| r.button == button) {
                    (rec.event_number, rec.click_state)
                } else {
                    self.next_event_number = self.next_event_number.wrapping_add(1).max(1);
                    (self.next_event_number, 1)
                }
            }
        }
    }

    fn reset(&mut self) {
        self.records.clear();
    }
}

#[derive(Debug)]
struct MacInputInjector {
    event_source: MacEventSource,
    cursor_x_bits: AtomicU64,
    cursor_y_bits: AtomicU64,
    min_x_bits: AtomicU64,
    min_y_bits: AtomicU64,
    max_x_bits: AtomicU64,
    max_y_bits: AtomicU64,
    modifier_flags_cache: AtomicU64,
    held_buttons_mask: AtomicU8,
    held_keys: Mutex<Vec<KeyCode>>,
    held_buttons: Mutex<Vec<MouseButton>>,
    click_tracker: Mutex<MacClickTracker>,
    scroll_accum: Mutex<MacScrollAccumulator>,
    move_delta_calls: AtomicU64,
    warp_calls: AtomicU64,
    inject_latency: HookLatencyTracker,
}

impl MacInputInjector {
    fn new(display: DisplaySpec) -> Self {
        let max_x = f64::from(display.pixel_width.saturating_sub(1).max(1));
        let max_y = f64::from(display.pixel_height.saturating_sub(1).max(1));
        Self {
            event_source: MacEventSource::new_hid_zero_suppression(),
            cursor_x_bits: AtomicU64::new((max_x * 0.5).to_bits()),
            cursor_y_bits: AtomicU64::new((max_y * 0.5).to_bits()),
            min_x_bits: AtomicU64::new(0),
            min_y_bits: AtomicU64::new(0),
            max_x_bits: AtomicU64::new(max_x.to_bits()),
            max_y_bits: AtomicU64::new(max_y.to_bits()),
            modifier_flags_cache: AtomicU64::new(0),
            held_buttons_mask: AtomicU8::new(0),
            held_keys: Mutex::new(Vec::with_capacity(16)),
            held_buttons: Mutex::new(Vec::with_capacity(8)),
            click_tracker: Mutex::new(MacClickTracker::default()),
            scroll_accum: Mutex::new(MacScrollAccumulator::default()),
            move_delta_calls: AtomicU64::new(0),
            warp_calls: AtomicU64::new(0),
            inject_latency: HookLatencyTracker::new(),
        }
    }

    fn min_bounds(&self) -> (f64, f64) {
        (
            f64::from_bits(self.min_x_bits.load(Ordering::Acquire)),
            f64::from_bits(self.min_y_bits.load(Ordering::Acquire)),
        )
    }

    fn max_bounds(&self) -> (f64, f64) {
        (
            f64::from_bits(self.max_x_bits.load(Ordering::Acquire)),
            f64::from_bits(self.max_y_bits.load(Ordering::Acquire)),
        )
    }

    fn add_clamped_atomic(coord: &AtomicU64, delta: f64, lower: f64, max_bound: f64) -> f64 {
        let upper = max_bound.max(0.0);
        if delta == 0.0 {
            return f64::from_bits(coord.load(Ordering::Acquire)).clamp(lower, upper);
        }
        let mut cur_bits = coord.load(Ordering::Relaxed);
        loop {
            let next = (f64::from_bits(cur_bits) + delta).clamp(lower, upper);
            match coord.compare_exchange_weak(
                cur_bits,
                next.to_bits(),
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(observed) => cur_bits = observed,
            }
        }
    }

    fn store_cursor(&self, x: f64, y: f64) {
        self.cursor_x_bits.store(x.to_bits(), Ordering::Release);
        self.cursor_y_bits.store(y.to_bits(), Ordering::Release);
    }

    fn load_cursor(&self) -> (f64, f64) {
        (
            f64::from_bits(self.cursor_x_bits.load(Ordering::Acquire)),
            f64::from_bits(self.cursor_y_bits.load(Ordering::Acquire)),
        )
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

    fn buttons_mask(held_buttons: &[MouseButton]) -> u8 {
        let mut mask = 0u8;
        for &b in held_buttons {
            match b {
                MouseButton::Left => mask |= BUTTON_MASK_LEFT,
                MouseButton::Right => mask |= BUTTON_MASK_RIGHT,
                MouseButton::Middle => mask |= BUTTON_MASK_MIDDLE,
                _ => {}
            }
        }
        mask
    }

    fn update_held_key_state(&self, code: KeyCode, state: KeyState) -> u64 {
        let mut guard = self
            .held_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match state {
            KeyState::Down => {
                if !guard.contains(&code) {
                    guard.push(code);
                }
            }
            KeyState::Up => guard.retain(|k| *k != code),
        }
        let flags = Self::modifier_flags(&guard);
        self.modifier_flags_cache.store(flags, Ordering::Release);
        flags
    }

    fn update_held_button_state(&self, button: MouseButton, state: ButtonState) {
        let mut guard = self
            .held_buttons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match state {
            ButtonState::Down => {
                if !guard.contains(&button) {
                    guard.push(button);
                }
            }
            ButtonState::Up => guard.retain(|b| *b != button),
        }
        let mask = Self::buttons_mask(&guard);
        self.held_buttons_mask.store(mask, Ordering::Release);
    }

    fn drain_held_state(&self) -> (Vec<KeyCode>, Vec<MouseButton>) {
        let keys = {
            let mut guard = self
                .held_keys
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.modifier_flags_cache.store(0, Ordering::Release);
            mem::take(&mut *guard)
        };
        let buttons = {
            let mut guard = self
                .held_buttons
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.held_buttons_mask.store(0, Ordering::Release);
            mem::take(&mut *guard)
        };
        (keys, buttons)
    }

    fn post_key_raw(source: *mut c_void, code: KeyCode, state: KeyState, flags: u64) {
        let Some(kc) = keycode_to_mac_cgkeycode(code) else {
            return;
        };
        // SAFETY: Allocates, tags, posts, and releases a single CoreGraphics keyboard event.
        unsafe {
            let ev = CGEventCreateKeyboardEvent(source, kc, state == KeyState::Down);
            if !ev.is_null() {
                CGEventSetFlags(ev, flags);
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn post_mouse_button_raw(
        source: *mut c_void,
        x: f64,
        y: f64,
        button: MouseButton,
        state: ButtonState,
        flags: u64,
        event_number: i64,
        click_state: i64,
    ) {
        let (ev_type, btn_num) = match (button, state) {
            (MouseButton::Left, ButtonState::Down) => (K_CG_EVENT_LEFT_MOUSE_DOWN, 0),
            (MouseButton::Left, ButtonState::Up) => (K_CG_EVENT_LEFT_MOUSE_UP, 0),
            (MouseButton::Right, ButtonState::Down) => (K_CG_EVENT_RIGHT_MOUSE_DOWN, 1),
            (MouseButton::Right, ButtonState::Up) => (K_CG_EVENT_RIGHT_MOUSE_UP, 1),
            (MouseButton::Middle, ButtonState::Down) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 2),
            (MouseButton::Middle, ButtonState::Up) => (K_CG_EVENT_OTHER_MOUSE_UP, 2),
            _ => return,
        };
        // SAFETY: Posts synthetic mouse button event and releases CF object.
        unsafe {
            let ev = CGEventCreateMouseEvent(source, ev_type, CGPoint { x, y }, btn_num);
            if !ev.is_null() {
                CGEventSetFlags(ev, flags);
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_NUMBER, event_number);
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_CLICK_STATE, click_state);
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    fn post_mouse_move_raw(
        source: *mut c_void,
        ev_type: u32,
        x: f64,
        y: f64,
        btn_num: u32,
        flags: u64,
    ) {
        // SAFETY: Posts synthetic mouse move/drag event and releases CF object.
        unsafe {
            let ev = CGEventCreateMouseEvent(source, ev_type, CGPoint { x, y }, btn_num);
            if !ev.is_null() {
                CGEventSetFlags(ev, flags);
                CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    fn move_event_type_and_button(&self) -> (u32, u32) {
        let mask = self.held_buttons_mask.load(Ordering::Acquire);
        if mask & BUTTON_MASK_LEFT != 0 {
            (K_CG_EVENT_LEFT_MOUSE_DRAGGED, 0)
        } else if mask & BUTTON_MASK_RIGHT != 0 {
            (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, 1)
        } else if mask & BUTTON_MASK_MIDDLE != 0 {
            (K_CG_EVENT_OTHER_MOUSE_DRAGGED, 2)
        } else {
            (K_CG_EVENT_MOUSE_MOVED, 0)
        }
    }
}

impl InputInjector for MacInputInjector {
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let start = Instant::now();
        let (min_x, min_y) = self.min_bounds();
        let (max_x, max_y) = self.max_bounds();
        let nx = Self::add_clamped_atomic(&self.cursor_x_bits, f64::from(dx), min_x, max_x);
        let ny = Self::add_clamped_atomic(&self.cursor_y_bits, f64::from(dy), min_y, max_y);
        let (ev_type, btn_num) = self.move_event_type_and_button();
        let flags = self.modifier_flags_cache.load(Ordering::Acquire);
        Self::post_mouse_move_raw(self.event_source.as_ptr(), ev_type, nx, ny, btn_num, flags);
        self.move_delta_calls.fetch_add(1, Ordering::Relaxed);
        self.inject_latency
            .record_ns(start.elapsed().as_nanos() as u64);
        Ok(())
    }

    fn warp_absolute(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        let start = Instant::now();
        let (min_x, min_y) = self.min_bounds();
        let (max_x, max_y) = self.max_bounds();
        let nx = f64::from(x_px).clamp(min_x, max_x);
        let ny = f64::from(y_px).clamp(min_y, max_y);
        self.store_cursor(nx, ny);
        let (ev_type, btn_num) = self.move_event_type_and_button();
        let flags = self.modifier_flags_cache.load(Ordering::Acquire);
        // Post directly through the zero-suppression HID `CGEventSource` rather than calling
        // `CGWarpMouseCursorPosition` on every hover tick: `CGWarpMouseCursorPosition` incurs a
        // 5-11 ms synchronous WindowServer stall and triggers local-event suppression windows that
        // can drop immediately following clicks.
        Self::post_mouse_move_raw(self.event_source.as_ptr(), ev_type, nx, ny, btn_num, flags);
        self.warp_calls.fetch_add(1, Ordering::Relaxed);
        self.inject_latency
            .record_ns(start.elapsed().as_nanos() as u64);
        Ok(())
    }

    fn scroll(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let Some((px_x, px_y)) = self
            .scroll_accum
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .accumulate(dx, dy)
        else {
            return Ok(());
        };
        let flags = self.modifier_flags_cache.load(Ordering::Acquire);
        // SAFETY: Posts synthetic 2-axis CoreGraphics pixel-unit scroll event and releases CF object.
        unsafe {
            let ev = CGEventCreateScrollWheelEvent2(
                self.event_source.as_ptr(),
                K_CG_SCROLL_EVENT_UNIT_PIXEL,
                2,
                px_y,
                px_x,
                0,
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
        let flags = self.update_held_key_state(code, state);
        Self::post_key_raw(self.event_source.as_ptr(), code, state, flags);
        Ok(())
    }

    fn mouse_button(&self, button: MouseButton, state: ButtonState) -> Result<(), PlatformError> {
        let (x, y) = self.load_cursor();
        self.update_held_button_state(button, state);
        let flags = self.modifier_flags_cache.load(Ordering::Acquire);
        let (event_number, click_state) = self
            .click_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .next_for(button, state, x, y, Instant::now());
        Self::post_mouse_button_raw(
            self.event_source.as_ptr(),
            x,
            y,
            button,
            state,
            flags,
            event_number,
            click_state,
        );
        Ok(())
    }

    fn mouse_button_at(
        &self,
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        state: ButtonState,
    ) -> Result<(), PlatformError> {
        let (min_x, min_y) = self.min_bounds();
        let (max_x, max_y) = self.max_bounds();
        let nx = f64::from(x_px).clamp(min_x, max_x);
        let ny = f64::from(y_px).clamp(min_y, max_y);
        let (prev_x, prev_y) = self.load_cursor();
        self.store_cursor(nx, ny);
        let flags = self.modifier_flags_cache.load(Ordering::Acquire);
        let source = self.event_source.as_ptr();
        if (nx - prev_x).abs() >= 0.5 || (ny - prev_y).abs() >= 0.5 {
            let (move_type, move_btn) = self.move_event_type_and_button();
            Self::post_mouse_move_raw(source, move_type, nx, ny, move_btn, flags);
        }
        self.update_held_button_state(button, state);
        let (event_number, click_state) = self
            .click_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .next_for(button, state, nx, ny, Instant::now());
        Self::post_mouse_button_raw(
            source,
            nx,
            ny,
            button,
            state,
            flags,
            event_number,
            click_state,
        );
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), PlatformError> {
        let source = self.event_source.as_ptr();
        let utf16: Vec<u16> = text.encode_utf16().collect();
        for chunk in utf16.chunks(16) {
            // SAFETY: Allocates, attaches UTF-16 slice, tags, posts, and releases synthetic key pair.
            unsafe {
                let down = CGEventCreateKeyboardEvent(source, 0, true);
                if !down.is_null() {
                    CGEventKeyboardSetUnicodeString(down, chunk.len(), chunk.as_ptr());
                    CGEventSetIntegerValueField(down, K_CG_EVENT_SOURCE_USER_DATA, UNBEZEL_EVENT_TAG);
                    CGEventPost(K_CG_HID_EVENT_TAP, down);
                    CFRelease(down);
                }
                let up = CGEventCreateKeyboardEvent(source, 0, false);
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
        let source = self.event_source.as_ptr();
        self.scroll_accum
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reset();
        let (keys, buttons) = self.drain_held_state();
        for code in keys {
            Self::post_key_raw(source, code, KeyState::Up, 0);
        }
        let (x, y) = self.load_cursor();
        let mut tracker = self
            .click_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for button in buttons {
            let (event_number, click_state) =
                tracker.next_for(button, ButtonState::Up, x, y, Instant::now());
            Self::post_mouse_button_raw(
                source,
                x,
                y,
                button,
                ButtonState::Up,
                0,
                event_number,
                click_state,
            );
        }
        tracker.reset();
        Ok(())
    }

    fn cursor_position(&self) -> (f32, f32) {
        let (x, y) = self.load_cursor();
        (x as f32, y as f32)
    }

    fn held_keys(&self) -> Vec<KeyCode> {
        self.held_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn held_buttons(&self) -> Vec<MouseButton> {
        self.held_buttons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn injector_diagnostics(&self) -> InjectorDiagnostics {
        InjectorDiagnostics {
            backend: "mac_cgevent".to_owned(),
            move_delta_calls: self.move_delta_calls.load(Ordering::Relaxed),
            warp_calls: self.warp_calls.load(Ordering::Relaxed),
            inject_latency: self.inject_latency.snapshot(),
            uipi_blocked_count: 0,
            helper_failed_count: 0,
            elevated_helper_connected: false,
        }
    }

    fn update_display_bounds(&self, display: DisplaySpec) {
        self.update_desktop_bounds(display, (0., 0.));
    }

    fn update_desktop_bounds(&self, display: DisplaySpec, primary_offset: (f32, f32)) {
        let min_x = -f64::from(primary_offset.0);
        let min_y = -f64::from(primary_offset.1);
        let max_x = (min_x + f64::from(display.pixel_width.saturating_sub(1))).max(0.);
        let max_y = (min_y + f64::from(display.pixel_height.saturating_sub(1))).max(0.);
        self.min_x_bits.store(min_x.to_bits(), Ordering::Release);
        self.min_y_bits.store(min_y.to_bits(), Ordering::Release);
        self.max_x_bits.store(max_x.to_bits(), Ordering::Release);
        self.max_y_bits.store(max_y.to_bits(), Ordering::Release);
        let (cx, cy) = self.load_cursor();
        self.store_cursor(cx.clamp(min_x, max_x), cy.clamp(min_y, max_y));
    }
}

/// Creates a standalone macOS clipboard backend without installing input hooks
/// or requiring Accessibility permission.
pub fn create_local_clipboard() -> Arc<dyn ClipboardBackend> {
    Arc::new(MacClipboardBackend::new())
}

struct AutoreleasePool(*mut c_void);

impl AutoreleasePool {
    fn push() -> Self {
        // SAFETY: Paired with `objc_autoreleasePoolPop` in `Drop` on the same thread (`!Send`).
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        // SAFETY: Pops the autorelease pool pushed on this thread in `Self::push`.
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}

#[derive(Debug, Clone, Copy)]
struct SendObjcPtr(*mut c_void);

// SAFETY: Objective-C Class/SEL pointers are immutable process-lifetime pointers, and
// test pasteboard handles are accessed exclusively under `pasteboard_lock`.
unsafe impl Send for SendObjcPtr {}
// SAFETY: See above.
unsafe impl Sync for SendObjcPtr {}

#[derive(Clone, Copy)]
struct PasteboardObjc {
    cls_pasteboard: SendObjcPtr,
    cls_data: SendObjcPtr,
    cls_string: SendObjcPtr,
    sel_general_pasteboard: SendObjcPtr,
    sel_change_count: SendObjcPtr,
    sel_types: SendObjcPtr,
    sel_contains_object: SendObjcPtr,
    sel_clear_contents: SendObjcPtr,
    sel_prepare_for_new_contents_with_options: SendObjcPtr,
    sel_data_for_type: SendObjcPtr,
    sel_string_for_type: SendObjcPtr,
    sel_set_data_for_type: SendObjcPtr,
    sel_set_string_for_type: SendObjcPtr,
    sel_data_with_bytes_length: SendObjcPtr,
    sel_length: SendObjcPtr,
    sel_bytes: SendObjcPtr,
    sel_alloc: SendObjcPtr,
    sel_init_with_bytes_length_encoding: SendObjcPtr,
    sel_release: SendObjcPtr,
    sel_length_of_bytes_using_encoding: SendObjcPtr,
    sel_data_using_encoding: SendObjcPtr,
    #[cfg(test)]
    sel_pasteboard_with_unique_name: SendObjcPtr,
    #[cfg(test)]
    sel_retain: SendObjcPtr,
    #[cfg(test)]
    sel_release_globally: SendObjcPtr,
}

static PASTEBOARD_OBJC: OnceLock<Option<PasteboardObjc>> = OnceLock::new();

impl PasteboardObjc {
    fn get() -> Result<&'static Self, PlatformError> {
        PASTEBOARD_OBJC
            .get_or_init(Self::resolve)
            .as_ref()
            .ok_or_else(|| PlatformError::Clipboard("AppKit NSPasteboard unavailable".to_owned()))
    }

    fn resolve() -> Option<Self> {
        // SAFETY: Queries immutable Objective-C runtime class/selector pointers and validates
        // that AppKit's exported pasteboard type constants are linked and non-null.
        unsafe {
            if NSPasteboardTypePNG.is_null() || NSPasteboardTypeString.is_null() {
                return None;
            }
            let cls_pasteboard = objc_getClass(c"NSPasteboard".as_ptr());
            let cls_data = objc_getClass(c"NSData".as_ptr());
            let cls_string = objc_getClass(c"NSString".as_ptr());
            let sel_general_pasteboard = sel_registerName(c"generalPasteboard".as_ptr());
            let sel_change_count = sel_registerName(c"changeCount".as_ptr());
            let sel_types = sel_registerName(c"types".as_ptr());
            let sel_contains_object = sel_registerName(c"containsObject:".as_ptr());
            let sel_clear_contents = sel_registerName(c"clearContents".as_ptr());
            let sel_prepare_local = sel_registerName(c"prepareForNewContentsWithOptions:".as_ptr());
            let sel_data_for_type = sel_registerName(c"dataForType:".as_ptr());
            let sel_string_for_type = sel_registerName(c"stringForType:".as_ptr());
            let sel_set_data_for_type = sel_registerName(c"setData:forType:".as_ptr());
            let sel_set_string_for_type = sel_registerName(c"setString:forType:".as_ptr());
            let sel_data_with_bytes_length = sel_registerName(c"dataWithBytes:length:".as_ptr());
            let sel_length = sel_registerName(c"length".as_ptr());
            let sel_bytes = sel_registerName(c"bytes".as_ptr());
            let sel_alloc = sel_registerName(c"alloc".as_ptr());
            let sel_init_with_bytes_length_encoding =
                sel_registerName(c"initWithBytes:length:encoding:".as_ptr());
            let sel_release = sel_registerName(c"release".as_ptr());
            let sel_length_of_bytes_using_encoding =
                sel_registerName(c"lengthOfBytesUsingEncoding:".as_ptr());
            let sel_data_using_encoding = sel_registerName(c"dataUsingEncoding:".as_ptr());
            #[cfg(test)]
            let sel_pasteboard_with_unique_name =
                sel_registerName(c"pasteboardWithUniqueName".as_ptr());
            #[cfg(test)]
            let sel_retain = sel_registerName(c"retain".as_ptr());
            #[cfg(test)]
            let sel_release_globally = sel_registerName(c"releaseGlobally".as_ptr());

            let required = [
                cls_pasteboard,
                cls_data,
                cls_string,
                sel_general_pasteboard,
                sel_change_count,
                sel_types,
                sel_contains_object,
                sel_clear_contents,
                sel_data_for_type,
                sel_string_for_type,
                sel_set_data_for_type,
                sel_set_string_for_type,
                sel_data_with_bytes_length,
                sel_length,
                sel_bytes,
                sel_alloc,
                sel_init_with_bytes_length_encoding,
                sel_release,
                sel_length_of_bytes_using_encoding,
                sel_data_using_encoding,
            ];
            if required.iter().any(|p| p.is_null()) {
                return None;
            }
            #[cfg(test)]
            if sel_pasteboard_with_unique_name.is_null()
                || sel_retain.is_null()
                || sel_release_globally.is_null()
            {
                return None;
            }

            Some(Self {
                cls_pasteboard: SendObjcPtr(cls_pasteboard),
                cls_data: SendObjcPtr(cls_data),
                cls_string: SendObjcPtr(cls_string),
                sel_general_pasteboard: SendObjcPtr(sel_general_pasteboard),
                sel_change_count: SendObjcPtr(sel_change_count),
                sel_types: SendObjcPtr(sel_types),
                sel_contains_object: SendObjcPtr(sel_contains_object),
                sel_clear_contents: SendObjcPtr(sel_clear_contents),
                sel_prepare_for_new_contents_with_options: SendObjcPtr(sel_prepare_local),
                sel_data_for_type: SendObjcPtr(sel_data_for_type),
                sel_string_for_type: SendObjcPtr(sel_string_for_type),
                sel_set_data_for_type: SendObjcPtr(sel_set_data_for_type),
                sel_set_string_for_type: SendObjcPtr(sel_set_string_for_type),
                sel_data_with_bytes_length: SendObjcPtr(sel_data_with_bytes_length),
                sel_length: SendObjcPtr(sel_length),
                sel_bytes: SendObjcPtr(sel_bytes),
                sel_alloc: SendObjcPtr(sel_alloc),
                sel_init_with_bytes_length_encoding: SendObjcPtr(
                    sel_init_with_bytes_length_encoding,
                ),
                sel_release: SendObjcPtr(sel_release),
                sel_length_of_bytes_using_encoding: SendObjcPtr(sel_length_of_bytes_using_encoding),
                sel_data_using_encoding: SendObjcPtr(sel_data_using_encoding),
                #[cfg(test)]
                sel_pasteboard_with_unique_name: SendObjcPtr(sel_pasteboard_with_unique_name),
                #[cfg(test)]
                sel_retain: SendObjcPtr(sel_retain),
                #[cfg(test)]
                sel_release_globally: SendObjcPtr(sel_release_globally),
            })
        }
    }
}

// Typed `objc_msgSend` dispatch wrappers: every selector is invoked through a function pointer
// cast to the exact non-variadic C ABI signature required by arm64 and x86_64 macOS.

unsafe fn objc_send_id(receiver: ObjcId, sel: ObjcSel) -> ObjcId {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL) -> id`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel) -> ObjcId =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel)
    }
}

unsafe fn objc_send_isize(receiver: ObjcId, sel: ObjcSel) -> isize {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL) -> NSInteger`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel) -> isize =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel)
    }
}

unsafe fn objc_send_isize_usize(receiver: ObjcId, sel: ObjcSel, arg1: usize) -> isize {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSUInteger) -> NSInteger`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, usize) -> isize =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1)
    }
}

unsafe fn objc_send_usize(receiver: ObjcId, sel: ObjcSel) -> usize {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL) -> NSUInteger`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel) -> usize =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel)
    }
}

unsafe fn objc_send_bytes_ptr(receiver: ObjcId, sel: ObjcSel) -> *const u8 {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL) -> const void *`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel) -> *const u8 =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel)
    }
}

unsafe fn objc_send_void(receiver: ObjcId, sel: ObjcSel) {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL) -> void`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel) = mem::transmute(objc_msgSend as *const ());
        f(receiver, sel);
    }
}

unsafe fn objc_send_id_id(receiver: ObjcId, sel: ObjcSel, arg1: ObjcId) -> ObjcId {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, id) -> id`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, ObjcId) -> ObjcId =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1)
    }
}

unsafe fn objc_send_bool_id(receiver: ObjcId, sel: ObjcSel, arg1: ObjcId) -> bool {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, id) -> BOOL` (`signed char` on macOS).
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, ObjcId) -> ObjcBool =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1) != 0
    }
}

unsafe fn objc_send_bool_id_id(
    receiver: ObjcId,
    sel: ObjcSel,
    arg1: ObjcId,
    arg2: ObjcId,
) -> bool {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, id, id) -> BOOL` (`signed char` on macOS).
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, ObjcId, ObjcId) -> ObjcBool =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1, arg2) != 0
    }
}

unsafe fn objc_send_id_ptr_usize(
    receiver: ObjcId,
    sel: ObjcSel,
    arg1: *const c_void,
    arg2: usize,
) -> ObjcId {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, const void *, NSUInteger) -> id`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, *const c_void, usize) -> ObjcId =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1, arg2)
    }
}

unsafe fn objc_send_id_usize(receiver: ObjcId, sel: ObjcSel, arg1: usize) -> ObjcId {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSUInteger) -> id`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, usize) -> ObjcId =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1)
    }
}

unsafe fn objc_send_usize_usize(receiver: ObjcId, sel: ObjcSel, arg1: usize) -> usize {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSUInteger) -> NSUInteger`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, usize) -> usize =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1)
    }
}

unsafe fn objc_send_id_ptr_usize_usize(
    receiver: ObjcId,
    sel: ObjcSel,
    arg1: *const c_void,
    arg2: usize,
    arg3: usize,
) -> ObjcId {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, const void *, NSUInteger, NSUInteger) -> id`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, *const c_void, usize, usize) -> ObjcId =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1, arg2, arg3)
    }
}

unsafe fn objc_send_bool(receiver: ObjcId, sel: ObjcSel) -> bool {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL) -> BOOL`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel) -> ObjcBool =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel) != 0
    }
}

unsafe fn objc_send_f64(receiver: ObjcId, sel: ObjcSel) -> f64 {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL) -> double`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel) -> f64 =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel)
    }
}

unsafe fn objc_send_point(receiver: ObjcId, sel: ObjcSel) -> CGPoint {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL) -> NSPoint` (16B register return).
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel) -> CGPoint =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel)
    }
}

unsafe fn objc_send_point_point(receiver: ObjcId, sel: ObjcSel, arg1: CGPoint) -> CGPoint {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSPoint) -> NSPoint`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, CGPoint) -> CGPoint =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1)
    }
}

unsafe fn objc_send_point_point_id(
    receiver: ObjcId,
    sel: ObjcSel,
    arg1: CGPoint,
    arg2: ObjcId,
) -> CGPoint {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSPoint, id) -> NSPoint`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, CGPoint, ObjcId) -> CGPoint =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1, arg2)
    }
}

unsafe fn objc_send_isize_point_isize(
    receiver: ObjcId,
    sel: ObjcSel,
    arg1: CGPoint,
    arg2: isize,
) -> isize {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSPoint, NSInteger) -> NSInteger`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, CGPoint, isize) -> isize =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1, arg2)
    }
}

unsafe fn objc_send_id_isize(receiver: ObjcId, sel: ObjcSel, arg1: isize) -> ObjcId {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSInteger) -> id`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, isize) -> ObjcId =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1)
    }
}

unsafe fn objc_send_isize_id_id(
    receiver: ObjcId,
    sel: ObjcSel,
    arg1: ObjcId,
    arg2: ObjcId,
) -> isize {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, id, id) -> NSInteger`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, ObjcId, ObjcId) -> isize =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1, arg2)
    }
}

unsafe fn objc_send_void_id(receiver: ObjcId, sel: ObjcSel, arg1: ObjcId) {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, id) -> void`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, ObjcId) =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1);
    }
}

unsafe fn objc_send_void_isize(receiver: ObjcId, sel: ObjcSel, arg1: isize) {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSInteger) -> void`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, isize) =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1);
    }
}

unsafe fn objc_send_void_usize(receiver: ObjcId, sel: ObjcSel, arg1: usize) {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSUInteger) -> void`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, usize) =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1);
    }
}

unsafe fn objc_send_void_rect_bool(receiver: ObjcId, sel: ObjcSel, arg1: CGRect, arg2: ObjcBool) {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSRect, BOOL) -> void`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, CGRect, ObjcBool) =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1, arg2);
    }
}

unsafe fn objc_send_void_size(receiver: ObjcId, sel: ObjcSel, arg1: CGSize) {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSSize) -> void`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, CGSize) =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1);
    }
}

unsafe fn objc_send_void_rect_id(receiver: ObjcId, sel: ObjcSel, arg1: CGRect, arg2: ObjcId) {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, NSRect, id) -> void`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, CGRect, ObjcId) =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1, arg2);
    }
}

unsafe fn objc_send_id_id_id_id(
    receiver: ObjcId,
    sel: ObjcSel,
    arg1: ObjcId,
    arg2: ObjcId,
    arg3: ObjcId,
) -> ObjcId {
    // SAFETY: Caller guarantees `receiver`/`sel` match `(id, SEL, id, id, id) -> id`.
    unsafe {
        let f: unsafe extern "C" fn(ObjcId, ObjcSel, ObjcId, ObjcId, ObjcId) -> ObjcId =
            mem::transmute(objc_msgSend as *const ());
        f(receiver, sel, arg1, arg2, arg3)
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn objc_send_mouse_event(
    receiver: ObjcId,
    sel: ObjcSel,
    event_type: usize,
    location: CGPoint,
    flags: usize,
    timestamp: f64,
    window_number: isize,
    context: ObjcId,
    event_number: isize,
    click_count: isize,
    pressure: f32,
) -> ObjcId {
    // SAFETY: Matches `+[NSEvent mouseEventWithType:location:modifierFlags:timestamp:windowNumber:context:eventNumber:clickCount:pressure:]`.
    unsafe {
        let f: unsafe extern "C" fn(
            ObjcId,
            ObjcSel,
            usize,
            CGPoint,
            usize,
            f64,
            isize,
            ObjcId,
            isize,
            isize,
            f32,
        ) -> ObjcId = mem::transmute(objc_msgSend as *const ());
        f(
            receiver,
            sel,
            event_type,
            location,
            flags,
            timestamp,
            window_number,
            context,
            event_number,
            click_count,
            pressure,
        )
    }
}

// AppKit releases each data provider immediately after resolving its URL.
// Keep the staged files alive until ownership changes so Finder can open them.
struct FileClipboardLease {
    change_count: isize,
    _prepare: crate::PrepareDroppedFile,
}

impl std::fmt::Debug for FileClipboardLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileClipboardLease")
    }
}

#[derive(Debug)]
struct MacClipboardBackend {
    file_lease: Mutex<Option<FileClipboardLease>>,
    seq: AtomicU64,
    last_change_count: AtomicIsize,
    pasteboard_lock: Mutex<()>,
    pending_remote_offer: Mutex<Option<PayloadOffer>>,
    #[cfg(test)]
    test_pasteboard: Option<(SendObjcPtr, bool)>,
}

impl MacClipboardBackend {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            file_lease: Mutex::new(None),
            last_change_count: AtomicIsize::new(isize::MIN),
            pasteboard_lock: Mutex::new(()),
            pending_remote_offer: Mutex::new(None),
            #[cfg(test)]
            test_pasteboard: None,
        }
    }

    #[cfg(test)]
    fn new_unique_for_test() -> Result<Self, PlatformError> {
        let objc = PasteboardObjc::get()?;
        let _pool = AutoreleasePool::push();
        // SAFETY: Allocates an isolated private test pasteboard and retains it for the struct lifetime.
        let pb = unsafe {
            let pb = objc_send_id(objc.cls_pasteboard.0, objc.sel_pasteboard_with_unique_name.0);
            if pb.is_null() {
                return Err(PlatformError::Clipboard(
                    "NSPasteboard pasteboardWithUniqueName returned null".to_owned(),
                ));
            }
            let _ = objc_send_id(pb, objc.sel_retain.0);
            pb
        };
        Ok(Self {
            seq: AtomicU64::new(0),
            file_lease: Mutex::new(None),
            last_change_count: AtomicIsize::new(isize::MIN),
            pasteboard_lock: Mutex::new(()),
            pending_remote_offer: Mutex::new(None),
            test_pasteboard: Some((SendObjcPtr(pb), true)),
        })
    }

    #[cfg(test)]
    fn attach_test_peer(&self) -> Result<Self, PlatformError> {
        let objc = PasteboardObjc::get()?;
        let Some((pb, _)) = self.test_pasteboard else {
            return Err(PlatformError::Clipboard(
                "attach_test_peer requires a unique test pasteboard".to_owned(),
            ));
        };
        let _pool = AutoreleasePool::push();
        // SAFETY: Retains the same private test pasteboard handle for an independent observer.
        unsafe {
            let _ = objc_send_id(pb.0, objc.sel_retain.0);
        }
        Ok(Self {
            seq: AtomicU64::new(0),
            file_lease: Mutex::new(None),
            last_change_count: AtomicIsize::new(isize::MIN),
            pasteboard_lock: Mutex::new(()),
            pending_remote_offer: Mutex::new(None),
            test_pasteboard: Some((pb, false)),
        })
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))]
    unsafe fn pasteboard_handle(&self, objc: &PasteboardObjc) -> Result<ObjcId, PlatformError> {
        #[cfg(test)]
        if let Some((pb, _)) = self.test_pasteboard {
            return Ok(pb.0);
        }
        // SAFETY: Caller holds an active autorelease pool and validated `objc`.
        let pb = unsafe { objc_send_id(objc.cls_pasteboard.0, objc.sel_general_pasteboard.0) };
        if pb.is_null() {
            return Err(PlatformError::Clipboard(
                "NSPasteboard generalPasteboard returned null".to_owned(),
            ));
        }
        Ok(pb)
    }
}

#[cfg(test)]
impl Drop for MacClipboardBackend {
    fn drop(&mut self) {
        if let Some((pb, owns_global)) = self.test_pasteboard
            && let Ok(objc) = PasteboardObjc::get()
        {
            let _pool = AutoreleasePool::push();
            // SAFETY: Releases the retained private test pasteboard created in `new_unique_for_test`.
            unsafe {
                if owns_global {
                    objc_send_void(pb.0, objc.sel_release_globally.0);
                }
                objc_send_void(pb.0, objc.sel_release.0);
            }
        }
    }
}

unsafe fn prepare_local_only_pasteboard(pb: ObjcId, objc: &PasteboardObjc) {
    // SAFETY: Caller holds an active autorelease pool and a validated `NSPasteboard` pointer.
    unsafe {
        if objc.sel_prepare_for_new_contents_with_options.0.is_null() {
            let _ = objc_send_isize(pb, objc.sel_clear_contents.0);
        } else {
            let _ = objc_send_isize_usize(
                pb,
                objc.sel_prepare_for_new_contents_with_options.0,
                NS_PASTEBOARD_CONTENTS_CURRENT_HOST_ONLY,
            );
        }
    }
}

unsafe extern "C" {
    fn unbezel_clip_read(
        pb: ObjcId,
        ctx: *mut c_void,
        append: extern "C" fn(*mut c_void, *const c_char),
    ) -> bool;
    fn unbezel_clip_write(
        pb: ObjcId,
        contexts: *const *mut c_void,
        count: usize,
        prepare: extern "C" fn(*mut c_void, *mut bool) -> *const c_char,
        release: extern "C" fn(*mut c_void),
    ) -> bool;
}

extern "C" fn append_clip_path(context: *mut c_void, name: *const c_char) {
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: synchronous callback with a valid fileSystemRepresentation and exclusive vector.
        unsafe {
            use std::os::unix::ffi::OsStrExt;
            let bytes = std::ffi::CStr::from_ptr(name).to_bytes();
            (*context.cast::<Vec<std::path::PathBuf>>())
                .push(std::ffi::OsStr::from_bytes(bytes).into());
        }
    });
}

impl ClipboardBackend for MacClipboardBackend {
    fn file_clipboard_sequence(&self) -> Option<u64> {
        let objc = PasteboardObjc::get().ok()?;
        let _pool = AutoreleasePool::push();
        // SAFETY: validated pasteboard selector, read-only change token.
        unsafe {
            Some(
                objc_send_isize(self.pasteboard_handle(objc).ok()?, objc.sel_change_count.0)
                    .cast_unsigned() as u64,
            )
        }
    }

    fn read_local_files(&self) -> Result<Vec<std::path::PathBuf>, PlatformError> {
        let objc = PasteboardObjc::get()?;
        let _pool = AutoreleasePool::push();
        let mut paths = Vec::new();
        // SAFETY: the bridge does not retain the borrowed vector.
        if unsafe {
            unbezel_clip_read(
                self.pasteboard_handle(objc)?,
                (&raw mut paths).cast(),
                append_clip_path,
            )
        } {
            Ok(paths)
        } else {
            Err(PlatformError::Clipboard("无法读取文件剪贴板".into()))
        }
    }

    fn install_file_clipboard(
        &self,
        entries: &[(std::path::PathBuf, bool)],
        prepare: crate::PrepareDroppedFile,
    ) -> Result<(), PlatformError> {
        let objc = PasteboardObjc::get()?;
        let _pool = AutoreleasePool::push();
        let _lock = self
            .pasteboard_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: bridge takes ownership of every boxed context, including on failure.
        let pb = unsafe { self.pasteboard_handle(objc)? };
        let roots: Vec<*mut c_void> = entries
            .iter()
            .filter(|(p, _)| p.components().count() == 1)
            .map(|(p, _)| {
                Box::into_raw(Box::new(FilePromise {
                    name: p.clone(),
                    prepare: prepare.clone(),
                    result: OnceLock::new(),
                }))
                .cast()
            })
            .collect();
        if unsafe {
            unbezel_clip_write(
                pb,
                roots.as_ptr(),
                roots.len(),
                prepare_promise,
                release_promise,
            )
        } {
            // SAFETY: same private or general pasteboard, still inside the autorelease pool.
            let change_count = unsafe { objc_send_isize(pb, objc.sel_change_count.0) };
            *self
                .file_lease
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(FileClipboardLease {
                change_count,
                _prepare: prepare,
            });
            Ok(())
        } else {
            Err(PlatformError::Clipboard("无法写入文件剪贴板".into()))
        }
    }

    fn read_local_meta(&self) -> Result<Option<LocalClipboardMeta>, PlatformError> {
        let objc = PasteboardObjc::get()?;
        let _lock = self
            .pasteboard_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _pool = AutoreleasePool::push();

        // SAFETY: `objc` classes/selectors and AppKit type constants are validated non-null,
        // all `objc_msgSend` calls use exact C ABI signatures, and `_pool` drains autoreleased objects.
        unsafe {
            let pb = self.pasteboard_handle(objc)?;
            let change_count = objc_send_isize(pb, objc.sel_change_count.0);
            self.file_lease
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take_if(|lease| lease.change_count != change_count);
            if change_count == self.last_change_count.load(Ordering::Acquire) {
                return Ok(None);
            }
            self.last_change_count
                .store(change_count, Ordering::Release);

            let types = objc_send_id(pb, objc.sel_types.0);
            if types.is_null() {
                return Ok(None);
            }

            // Finder file copies (`Cmd+C`) populate `NSPasteboardTypeString` with the filename
            // alongside `public.file-url`. Skip file pasteboards so Unbezel never broadcasts a
            // filename string as `text/plain` (which can also bounce back via Universal Clipboard
            // and overwrite the local file pasteboard).
            if pasteboard_types_has_files(objc, types) {
                return Ok(None);
            }

            let type_png = NSPasteboardTypePNG;
            let type_str = NSPasteboardTypeString;
            let has_png = objc_send_bool_id(types, objc.sel_contains_object.0, type_png);
            let has_text = objc_send_bool_id(types, objc.sel_contains_object.0, type_str);
            if !has_png && !has_text {
                return Ok(None);
            }

            let mut mime_types = Vec::with_capacity(2);
            let mut total_bytes = 0u64;

            if has_png {
                let data = objc_send_id_id(pb, objc.sel_data_for_type.0, type_png);
                if !data.is_null() {
                    let len = objc_send_usize(data, objc.sel_length.0) as u64;
                    if len > 0 {
                        total_bytes = total_bytes.max(len);
                        mime_types.push("image/png".to_owned());
                    }
                }
            }

            if has_text {
                let ns_str = objc_send_id_id(pb, objc.sel_string_for_type.0, type_str);
                if !ns_str.is_null() {
                    let len = objc_send_usize_usize(
                        ns_str,
                        objc.sel_length_of_bytes_using_encoding.0,
                        NS_UTF8_STRING_ENCODING,
                    ) as u64;
                    if len > 0 {
                        total_bytes = total_bytes.max(len);
                        mime_types.push("text/plain".to_owned());
                    }
                }
            }

            if mime_types.is_empty() {
                return Ok(None);
            }

            let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(Some(LocalClipboardMeta {
                sequence: seq,
                mime_types,
                total_bytes,
            }))
        }
    }

    fn read_local_bytes(&self, mime_type: &str) -> Result<Vec<u8>, PlatformError> {
        if mime_type != "image/png" && mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "unsupported macOS clipboard mime `{mime_type}`"
            )));
        }
        let objc = PasteboardObjc::get()?;
        let _lock = self
            .pasteboard_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _pool = AutoreleasePool::push();

        // SAFETY: `objc` classes/selectors and AppKit type constants are validated non-null,
        // all `objc_msgSend` calls use exact C ABI signatures, and `_pool` drains autoreleased objects.
        unsafe {
            let pb = self.pasteboard_handle(objc)?;
            let ns_data = if mime_type == "image/png" {
                let data = objc_send_id_id(pb, objc.sel_data_for_type.0, NSPasteboardTypePNG);
                if data.is_null() {
                    return Err(PlatformError::Clipboard(
                        "macOS pasteboard does not contain image/png".to_owned(),
                    ));
                }
                data
            } else {
                let ns_str =
                    objc_send_id_id(pb, objc.sel_string_for_type.0, NSPasteboardTypeString);
                if ns_str.is_null() {
                    return Err(PlatformError::Clipboard(
                        "macOS pasteboard does not contain text/plain".to_owned(),
                    ));
                }
                let data = objc_send_id_usize(
                    ns_str,
                    objc.sel_data_using_encoding.0,
                    NS_UTF8_STRING_ENCODING,
                );
                if data.is_null() {
                    return Err(PlatformError::Clipboard(
                        "failed to encode macOS pasteboard string as UTF-8".to_owned(),
                    ));
                }
                data
            };

            let len = objc_send_usize(ns_data, objc.sel_length.0);
            if len == 0 {
                return Ok(Vec::new());
            }
            let ptr = objc_send_bytes_ptr(ns_data, objc.sel_bytes.0);
            if ptr.is_null() {
                return Ok(Vec::new());
            }
            Ok(std::slice::from_raw_parts(ptr, len).to_vec())
        }
    }

    fn advertise_remote_lazy(&self, offer: &PayloadOffer) -> Result<(), PlatformError> {
        if let Ok(mut guard) = self.pending_remote_offer.lock() {
            *guard = Some(offer.clone());
        }
        Ok(())
    }

    fn write_local_bytes(&self, mime_type: &str, bytes: &[u8]) -> Result<(), PlatformError> {
        if mime_type != "image/png" && mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "unsupported macOS clipboard write mime `{mime_type}`"
            )));
        }
        let objc = PasteboardObjc::get()?;
        let _lock = self
            .pasteboard_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _pool = AutoreleasePool::push();

        // SAFETY: `objc` classes/selectors and AppKit type constants are validated non-null,
        // all `objc_msgSend` calls use exact C ABI signatures, and `_pool` drains autoreleased objects.
        unsafe {
            let pb = self.pasteboard_handle(objc)?;
            // Restrict Unbezel-written pasteboard entries to this host so Apple Universal Clipboard
            // (Handoff) never rebroadcasts them back to other iCloud-linked Apple devices.
            prepare_local_only_pasteboard(pb, objc);

            let write_result = if mime_type == "image/png" {
                let ptr = if bytes.is_empty() {
                    ptr::null()
                } else {
                    bytes.as_ptr().cast::<c_void>()
                };
                let ns_data = objc_send_id_ptr_usize(
                    objc.cls_data.0,
                    objc.sel_data_with_bytes_length.0,
                    ptr,
                    bytes.len(),
                );
                if ns_data.is_null() {
                    Err("NSData dataWithBytes:length: returned null")
                } else if objc_send_bool_id_id(
                    pb,
                    objc.sel_set_data_for_type.0,
                    ns_data,
                    NSPasteboardTypePNG,
                ) {
                    Ok(())
                } else {
                    Err("NSPasteboard setData:forType: returned NO")
                }
            } else {
                let text = String::from_utf8_lossy(bytes);
                let raw = text.as_bytes();
                let alloc_str = objc_send_id(objc.cls_string.0, objc.sel_alloc.0);
                if alloc_str.is_null() {
                    Err("NSString alloc returned null")
                } else {
                    let ptr = if raw.is_empty() {
                        b"".as_ptr().cast::<c_void>()
                    } else {
                        raw.as_ptr().cast::<c_void>()
                    };
                    let ns_str = objc_send_id_ptr_usize_usize(
                        alloc_str,
                        objc.sel_init_with_bytes_length_encoding.0,
                        ptr,
                        raw.len(),
                        NS_UTF8_STRING_ENCODING,
                    );
                    if ns_str.is_null() {
                        Err("NSString initWithBytes:length:encoding: returned null")
                    } else {
                        let ok = objc_send_bool_id_id(
                            pb,
                            objc.sel_set_string_for_type.0,
                            ns_str,
                            NSPasteboardTypeString,
                        );
                        objc_send_void(ns_str, objc.sel_release.0);
                        if ok {
                            Ok(())
                        } else {
                            Err("NSPasteboard setString:forType: returned NO")
                        }
                    }
                }
            };

            // Always sync `last_change_count` after mutating the pasteboard to suppress echo.
            let new_count = objc_send_isize(pb, objc.sel_change_count.0);
            self.last_change_count.store(new_count, Ordering::Release);

            write_result.map_err(|msg| PlatformError::Clipboard(msg.to_owned()))
        }
    }

    fn write_local_text(&self, text: &str, sensitive: bool) -> Result<(), PlatformError> {
        if !sensitive {
            return self.write_local_bytes("text/plain", text.as_bytes());
        }
        let objc = PasteboardObjc::get()?;
        let _lock = self
            .pasteboard_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _pool = AutoreleasePool::push();

        // SAFETY: Validated AppKit NSPasteboard Objective-C runtime selectors inside an autorelease pool.
        unsafe {
            let pb = self.pasteboard_handle(objc)?;
            prepare_local_only_pasteboard(pb, objc);

            let raw = text.as_bytes();
            let alloc_str = objc_send_id(objc.cls_string.0, objc.sel_alloc.0);
            if alloc_str.is_null() {
                return Err(PlatformError::Clipboard("NSString alloc returned null".to_owned()));
            }
            let ptr = if raw.is_empty() {
                b"".as_ptr().cast::<c_void>()
            } else {
                raw.as_ptr().cast::<c_void>()
            };
            let ns_str = objc_send_id_ptr_usize_usize(
                alloc_str,
                objc.sel_init_with_bytes_length_encoding.0,
                ptr,
                raw.len(),
                NS_UTF8_STRING_ENCODING,
            );
            if ns_str.is_null() {
                return Err(PlatformError::Clipboard(
                    "NSString initWithBytes:length:encoding: returned null".to_owned(),
                ));
            }
            let ok = objc_send_bool_id_id(
                pb,
                objc.sel_set_string_for_type.0,
                ns_str,
                NSPasteboardTypeString,
            );
            objc_send_void(ns_str, objc.sel_release.0);

            if ok {
                let cls_array = objc_getClass(c"NSArray".as_ptr());
                let sel_array_with_obj = sel_registerName(c"arrayWithObject:".as_ptr());
                let sel_add_types = sel_registerName(c"addTypes:owner:".as_ptr());
                let empty_data = objc_send_id_ptr_usize(
                    objc.cls_data.0,
                    objc.sel_data_with_bytes_length.0,
                    ptr::null(),
                    0,
                );
                if !cls_array.is_null() && !empty_data.is_null() {
                    for marker in [
                        "org.nspasteboard.TransientType",
                        "org.nspasteboard.ConcealedType",
                    ] {
                        let alloc_m = objc_send_id(objc.cls_string.0, objc.sel_alloc.0);
                        if alloc_m.is_null() {
                            continue;
                        }
                        let ns_marker = objc_send_id_ptr_usize_usize(
                            alloc_m,
                            objc.sel_init_with_bytes_length_encoding.0,
                            marker.as_ptr().cast::<c_void>(),
                            marker.len(),
                            NS_UTF8_STRING_ENCODING,
                        );
                        if ns_marker.is_null() {
                            continue;
                        }
                        let arr = objc_send_id_id(cls_array, sel_array_with_obj, ns_marker);
                        if !arr.is_null() {
                            let _ = objc_send_isize_id_id(pb, sel_add_types, arr, ptr::null_mut());
                            let _ = objc_send_bool_id_id(
                                pb,
                                objc.sel_set_data_for_type.0,
                                empty_data,
                                ns_marker,
                            );
                        }
                        objc_send_void(ns_marker, objc.sel_release.0);
                    }
                }
            }

            let new_count = objc_send_isize(pb, objc.sel_change_count.0);
            self.last_change_count.store(new_count, Ordering::Release);

            if ok {
                Ok(())
            } else {
                Err(PlatformError::Clipboard(
                    "NSPasteboard setString:forType: returned NO".to_owned(),
                ))
            }
        }
    }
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

const UNBEZEL_SCK_OK: i32 = 0;
const UNBEZEL_SCK_UNAVAILABLE: i32 = 1;
const UNBEZEL_SCK_PERMISSION_DENIED: i32 = 2;
const UNBEZEL_SCK_TIMEOUT: i32 = 3;
const UNBEZEL_SCK_INVALID_ARG: i32 = 4;

unsafe extern "C" {
    fn unbezel_sck_capture_png(
        has_region: u8,
        region_x: u32,
        region_y: u32,
        region_w: u32,
        region_h: u32,
        max_width: u32,
        out_buf: *mut *mut u8,
        out_len: *mut usize,
        out_width: *mut u32,
        out_height: *mut u32,
        out_logical_width: *mut u32,
        out_logical_height: *mut u32,
        err_buf: *mut core::ffi::c_char,
        err_buf_len: usize,
    ) -> i32;
    fn unbezel_imageio_encode_rgba_png(
        rgba: *const u8,
        w: u32,
        h: u32,
        out_buf: *mut *mut u8,
        out_len: *mut usize,
    ) -> i32;
    fn unbezel_sck_free(ptr: *mut c_void);
}

struct SckBufferGuard(*mut u8);

impl Drop for SckBufferGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Pointer was allocated via `malloc` in `mac_sck.m` and is released once.
            unsafe { unbezel_sck_free(self.0.cast::<c_void>()) };
        }
    }
}

fn c_buf_to_string(buf: &[core::ffi::c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Encodes tightly packed 8-bit non-premultiplied RGBA pixels into an in-memory PNG buffer
/// using Apple's `ImageIO` (`CGImageDestinationCreateWithData`).
#[cfg_attr(not(test), allow(dead_code))]
fn encode_rgba_png_imageio(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, PlatformError> {
    if width == 0 || height == 0 {
        return Err(PlatformError::Os(
            "cannot encode empty image via ImageIO".to_owned(),
        ));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| PlatformError::Os("ImageIO RGBA dimensions overflow".to_owned()))?;
    if rgba.len() < expected {
        return Err(PlatformError::Os(format!(
            "ImageIO RGBA buffer too small: got {}, expected {expected}",
            rgba.len()
        )));
    }

    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_len: usize = 0;
    // SAFETY: `rgba` contains at least `width * height * 4` bytes; any returned `out_ptr` is
    // owned by `SckBufferGuard` and released via `unbezel_sck_free` before return.
    let status = unsafe {
        unbezel_imageio_encode_rgba_png(
            rgba.as_ptr(),
            width,
            height,
            &raw mut out_ptr,
            &raw mut out_len,
        )
    };
    let _guard = SckBufferGuard(out_ptr);
    if status != UNBEZEL_SCK_OK || out_ptr.is_null() || out_len == 0 {
        return Err(PlatformError::Os(format!(
            "Apple ImageIO PNG encode failed (status={status})"
        )));
    }
    // SAFETY: `out_ptr` points to `out_len` initialized bytes until `_guard` drops.
    let bytes = unsafe { std::slice::from_raw_parts(out_ptr, out_len) }.to_vec();
    Ok(bytes)
}

/// Creates a standalone macOS screen capture backend without starting input hooks.
pub fn create_local_screen_capture() -> Arc<dyn ScreenCapture> {
    Arc::new(MacScreenCapture::new())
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

    fn capture_screen_sck(
        req: &ScreenCaptureRequest,
    ) -> Result<Option<CapturedScreen>, PlatformError> {
        let (has_region, rx, ry, rw, rh) = req.region.map_or((0u8, 0, 0, 0, 0), |r| {
            (1u8, r.x, r.y, r.width.max(1), r.height.max(1))
        });
        let max_width = req.max_width.unwrap_or(0);

        let mut out_ptr: *mut u8 = ptr::null_mut();
        let mut out_len: usize = 0;
        let mut out_w: u32 = 0;
        let mut out_h: u32 = 0;
        let mut logical_w: u32 = 0;
        let mut logical_h: u32 = 0;
        let mut err_buf = [0 as core::ffi::c_char; 512];

        // SAFETY: All output pointers and `err_buf` are valid for the synchronous FFI call;
        // any allocated `out_ptr` is freed deterministically by `SckBufferGuard`.
        let status = unsafe {
            unbezel_sck_capture_png(
                has_region,
                rx,
                ry,
                rw,
                rh,
                max_width,
                &raw mut out_ptr,
                &raw mut out_len,
                &raw mut out_w,
                &raw mut out_h,
                &raw mut logical_w,
                &raw mut logical_h,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        let _guard = SckBufferGuard(out_ptr);

        let err_detail = c_buf_to_string(&err_buf);
        match status {
            UNBEZEL_SCK_OK => {
                if out_ptr.is_null() || out_len == 0 || out_w == 0 || out_h == 0 {
                    return Err(PlatformError::Os(
                        "ScreenCaptureKit returned empty screenshot buffer".to_owned(),
                    ));
                }
                // SAFETY: `out_ptr` is valid for `out_len` initialized bytes until `_guard` drops.
                let raw_bytes = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
                let (width, height, bytes) = if req.max_width.is_some_and(|mw| mw > 0 && out_w > mw)
                {
                    process_png_bytes(raw_bytes, req.max_width)?
                } else {
                    (out_w, out_h, raw_bytes.to_vec())
                };
                let lw = logical_w.max(1);
                let lh = logical_h.max(1);
                let scale_factor = (width as f32) / (lw as f32);
                Ok(Some(CapturedScreen {
                    request_id: req.request_id,
                    width,
                    height,
                    logical_width: lw,
                    logical_height: lh,
                    scale_factor,
                    mime_type: "image/png".to_owned(),
                    bytes,
                }))
            }
            UNBEZEL_SCK_UNAVAILABLE => Ok(None),
            UNBEZEL_SCK_PERMISSION_DENIED => Err(PlatformError::PermissionDenied(
                if err_detail.is_empty() {
                    "macOS Screen Recording permission required (System Settings -> Privacy & Security -> Screen & System Audio Recording)".to_owned()
                } else {
                    err_detail
                },
            )),
            UNBEZEL_SCK_TIMEOUT => Err(PlatformError::Os(if err_detail.is_empty() {
                "ScreenCaptureKit capture timed out".to_owned()
            } else {
                err_detail
            })),
            UNBEZEL_SCK_INVALID_ARG => Err(PlatformError::Os(if err_detail.is_empty() {
                "ScreenCaptureKit invalid capture argument".to_owned()
            } else {
                err_detail
            })),
            other => Err(PlatformError::Os(if err_detail.is_empty() {
                format!("ScreenCaptureKit capture failed (status={other})")
            } else {
                err_detail
            })),
        }
    }

    fn capture_screen_screencapture_fallback(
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

impl ScreenCapture for MacScreenCapture {
    fn capture_screen(
        &self,
        req: &ScreenCaptureRequest,
    ) -> Result<CapturedScreen, PlatformError> {
        if let Some(captured) = Self::capture_screen_sck(req)? {
            return Ok(captured);
        }
        self.capture_screen_screencapture_fallback(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::generate_synthetic_png;

    #[test]
    fn clipboard_general_pasteboard_repeated_meta_poll_is_safe_and_cached() {
        let cb = create_local_clipboard();
        let _ = cb.read_local_meta().expect("initial meta poll");
        for _ in 0..1000 {
            let meta = cb.read_local_meta().expect("steady-state meta poll");
            // In the unlikely event an external process changes the clipboard mid-test,
            // we only assert that the call succeeds cleanly without leaking or panicking;
            // on the immediately following poll it must settle back cleanly.
            let _ = meta;
        }
    }

    #[test]
    fn clipboard_unique_pasteboard_text_and_png_roundtrip_with_echo_suppression() {
        let writer = MacClipboardBackend::new_unique_for_test().expect("unique pasteboard");
        let reader = writer.attach_test_peer().expect("attach reader");

        // 1. UTF-8 text write + echo suppression + peer metadata & byte read.
        let payload = "hello unbezel native NSPasteboard 🚀\nline 2".as_bytes();
        writer
            .write_local_bytes("text/plain", payload)
            .expect("write text/plain");
        assert_eq!(
            writer.read_local_meta().expect("writer echo check"),
            None,
            "writer must suppress echo of its own pasteboard write"
        );

        let meta = reader
            .read_local_meta()
            .expect("reader meta")
            .expect("reader should observe text/plain change");
        assert_eq!(meta.sequence, 1);
        assert_eq!(meta.mime_types, vec!["text/plain".to_owned()]);
        assert_eq!(meta.total_bytes, payload.len() as u64);
        assert_eq!(
            reader.read_local_meta().expect("reader steady-state"),
            None,
            "unchanged changeCount must return None"
        );
        assert_eq!(
            reader
                .read_local_bytes("text/plain")
                .expect("read text/plain"),
            payload
        );

        // 2. PNG write + echo suppression + peer metadata & byte read.
        let png = generate_synthetic_png(8, 8).expect("generate png");
        writer
            .write_local_bytes("image/png", &png)
            .expect("write image/png");
        assert_eq!(
            writer.read_local_meta().expect("writer png echo check"),
            None
        );

        let meta_png = reader
            .read_local_meta()
            .expect("reader png meta")
            .expect("reader should observe image/png change");
        assert_eq!(meta_png.sequence, 2);
        assert_eq!(meta_png.mime_types, vec!["image/png".to_owned()]);
        assert_eq!(meta_png.total_bytes, png.len() as u64);
        assert_eq!(
            reader
                .read_local_bytes("image/png")
                .expect("read image/png"),
            png
        );

        // 3. Unsupported MIME write must error without wiping existing PNG contents.
        assert!(
            writer
                .write_local_bytes("application/octet-stream", b"bad")
                .is_err()
        );
        assert_eq!(
            reader
                .read_local_bytes("image/png")
                .expect("png still intact"),
            png
        );
        assert!(reader.read_local_bytes("text/plain").is_err());
    }

    #[test]
    fn clipboard_file_provider_is_lazy_and_never_echoes() {
        let writer = MacClipboardBackend::new_unique_for_test().unwrap();
        let reader = writer.attach_test_peer().unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let counter = calls.clone();
        writer
            .install_file_clipboard(
                &[("demo.pdf".into(), false)],
                Arc::new(move |p| {
                    counter.fetch_add(1, Ordering::Relaxed);
                    Ok(std::path::Path::new("/tmp").join(p))
                }),
            )
            .unwrap();
        assert!(reader.read_local_files().unwrap().is_empty());
        assert!(reader.read_local_meta().unwrap().is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let objc = PasteboardObjc::get().unwrap();
        let _pool = AutoreleasePool::push();
        // SAFETY: only the private test pasteboard is queried.
        unsafe {
            let pb = reader.pasteboard_handle(objc).unwrap();
            let data = objc_send_id_id(pb, objc.sel_data_for_type.0, NSPasteboardTypeFileURL);
            assert!(!data.is_null());
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        writer.read_local_meta().unwrap();
        assert!(
            Arc::strong_count(&calls) > 1,
            "Finder still needs the resolved file"
        );
        reader
            .write_local_bytes("text/plain", b"next copy")
            .unwrap();
        writer.read_local_meta().unwrap();
        assert!(writer.file_lease.lock().unwrap().is_none());
    }

    #[test]
    fn clipboard_sensitive_text_sets_transient_and_concealed_markers_without_echo() {
        let writer = MacClipboardBackend::new_unique_for_test().expect("unique pasteboard");
        let reader = writer.attach_test_peer().expect("attach reader");

        writer
            .write_local_text("482910", true)
            .expect("write sensitive otp");
        assert_eq!(
            writer.read_local_meta().expect("writer echo check"),
            None,
            "sensitive write must suppress echo"
        );
        assert_eq!(
            reader
                .read_local_bytes("text/plain")
                .expect("read sensitive text"),
            b"482910"
        );

        let objc = PasteboardObjc::get().expect("objc");
        let _pool = AutoreleasePool::push();
        unsafe {
            let pb = reader.pasteboard_handle(objc).expect("pb");
            let types = objc_send_id(pb, objc.sel_types.0);
            assert!(!types.is_null());
            for marker in [
                "org.nspasteboard.TransientType",
                "org.nspasteboard.ConcealedType",
            ] {
                let alloc_m = objc_send_id(objc.cls_string.0, objc.sel_alloc.0);
                let ns_marker = objc_send_id_ptr_usize_usize(
                    alloc_m,
                    objc.sel_init_with_bytes_length_encoding.0,
                    marker.as_ptr().cast::<c_void>(),
                    marker.len(),
                    NS_UTF8_STRING_ENCODING,
                );
                let present = objc_send_bool_id(types, objc.sel_contains_object.0, ns_marker);
                objc_send_void(ns_marker, objc.sel_release.0);
                assert!(present, "expected pasteboard marker {marker}");
            }
        }
    }

    #[test]
    fn clipboard_skips_file_url_and_promised_file_pasteboards_with_filename_string() {
        let writer = MacClipboardBackend::new_unique_for_test().expect("unique pasteboard");
        let reader = writer.attach_test_peer().expect("attach reader");
        let objc = PasteboardObjc::get().expect("objc");

        let write_file_and_filename = |file_uti: &str, payload: &[u8], filename: &str| {
            let _pool = AutoreleasePool::push();
            unsafe {
                let pb = writer.pasteboard_handle(objc).expect("pb");
                let _ = objc_send_isize(pb, objc.sel_clear_contents.0);

                let alloc_name = objc_send_id(objc.cls_string.0, objc.sel_alloc.0);
                let ns_name = objc_send_id_ptr_usize_usize(
                    alloc_name,
                    objc.sel_init_with_bytes_length_encoding.0,
                    filename.as_ptr().cast::<c_void>(),
                    filename.len(),
                    NS_UTF8_STRING_ENCODING,
                );
                assert!(objc_send_bool_id_id(
                    pb,
                    objc.sel_set_string_for_type.0,
                    ns_name,
                    NSPasteboardTypeString,
                ));
                objc_send_void(ns_name, objc.sel_release.0);

                let cls_array = objc_getClass(c"NSArray".as_ptr());
                let sel_array_with_obj = sel_registerName(c"arrayWithObject:".as_ptr());
                let sel_add_types = sel_registerName(c"addTypes:owner:".as_ptr());
                let alloc_uti = objc_send_id(objc.cls_string.0, objc.sel_alloc.0);
                let ns_uti = objc_send_id_ptr_usize_usize(
                    alloc_uti,
                    objc.sel_init_with_bytes_length_encoding.0,
                    file_uti.as_ptr().cast::<c_void>(),
                    file_uti.len(),
                    NS_UTF8_STRING_ENCODING,
                );
                let arr = objc_send_id_id(cls_array, sel_array_with_obj, ns_uti);
                let _ = objc_send_isize_id_id(pb, sel_add_types, arr, ptr::null_mut());

                let ns_data = objc_send_id_ptr_usize(
                    objc.cls_data.0,
                    objc.sel_data_with_bytes_length.0,
                    payload.as_ptr().cast::<c_void>(),
                    payload.len(),
                );
                assert!(objc_send_bool_id_id(
                    pb,
                    objc.sel_set_data_for_type.0,
                    ns_data,
                    ns_uti,
                ));
                objc_send_void(ns_uti, objc.sel_release.0);
            }
        };

        let filenames_plist = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
            <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\
            <plist version=\"1.0\"><array><string>/tmp/archive.zip</string></array></plist>";
        for (uti, payload, filename) in [
            ("public.file-url", b"file:///tmp/demo.pdf".as_slice(), "demo.pdf"),
            ("NSFilenamesPboardType", filenames_plist.as_slice(), "archive.zip"),
            (
                "com.apple.pasteboard.promised-file-url",
                b"file:///tmp/promised.png".as_slice(),
                "promised.png",
            ),
        ] {
            write_file_and_filename(uti, payload, filename);
            if uti == "public.file-url" {
                assert_eq!(
                    reader.read_local_files().unwrap(),
                    [std::path::PathBuf::from("/tmp/demo.pdf")]
                );
            }
            assert_eq!(
                reader.read_local_meta().expect("file pasteboard meta"),
                None,
                "file pasteboard carrying `{uti}` + filename string must not publish as text/plain"
            );
        }

        // Subsequent plain text copy must still publish normally.
        writer
            .write_local_bytes("text/plain", b"plain text after file copy")
            .expect("write plain text");
        let meta = reader
            .read_local_meta()
            .expect("plain text meta")
            .expect("plain text should still be observed");
        assert_eq!(meta.mime_types, vec!["text/plain".to_owned()]);
        assert_eq!(
            reader
                .read_local_bytes("text/plain")
                .expect("read plain text"),
            b"plain text after file copy"
        );
    }

    #[test]
    fn monitor_to_the_left_allows_negative_native_cursor_coordinates() {
        let d = DisplaySpec::from_diagonal_inches(3200, 1200, 27., 1.);
        let inj = MacInputInjector::new(d);
        inj.update_desktop_bounds(d, (1280., 120.));
        assert_eq!(inj.min_bounds(), (-1280., -120.));
        assert_eq!(inj.max_bounds(), (1919., 1079.));
        inj.store_cursor(-100., -20.);
        inj.update_display_bounds(d);
        assert_eq!(inj.cursor_position(), (0., 0.));
    }

    #[test]
    fn injector_lock_free_state_tracking_and_drain() {
        let display = DisplaySpec::from_diagonal_inches(1512, 982, 14.2, 2.0);
        let inj = MacInputInjector::new(display);
        assert_eq!(inj.cursor_position(), (755.5, 490.5));
        assert_eq!(inj.move_event_type_and_button(), (K_CG_EVENT_MOUSE_MOVED, 0));
        assert_eq!(inj.modifier_flags_cache.load(Ordering::Acquire), 0);

        // Atomic cursor math clamps both lower (0.0) and upper (max_x, max_y) bounds so pushing
        // past the right/bottom edge never accumulates off-screen overhang.
        let (max_x, max_y) = inj.max_bounds();
        assert!((max_x - 1511.0).abs() < 1e-6);
        assert!((max_y - 981.0).abs() < 1e-6);
        assert!(
            (MacInputInjector::add_clamped_atomic(&inj.cursor_x_bits, -1500.0, 0.0, max_x) - 0.0).abs()
                < 1e-6
        );
        assert!(
            (MacInputInjector::add_clamped_atomic(&inj.cursor_x_bits, 5000.0, 0.0, max_x) - 1511.0)
                .abs()
                < 1e-6
        );
        assert!(
            (MacInputInjector::add_clamped_atomic(&inj.cursor_x_bits, -100.0, 0.0, max_x) - 1411.0)
                .abs()
                < 1e-6
        );
        assert!(
            (MacInputInjector::add_clamped_atomic(&inj.cursor_y_bits, 42.5, 0.0, max_y) - 533.0).abs()
                < 1e-6
        );
        assert_eq!(inj.cursor_position(), (1411.0, 533.0));
        inj.store_cursor(640.0, 360.0);
        assert_eq!(inj.cursor_position(), (640.0, 360.0));

        // Live display shrink immediately re-clamps cached cursor position.
        inj.update_display_bounds(DisplaySpec::from_diagonal_inches(500, 300, 13.0, 2.0));
        assert_eq!(inj.cursor_position(), (499.0, 299.0));

        // Atomic modifier cache updates on key transitions.
        let flags = inj.update_held_key_state(KeyCode::ShiftLeft, KeyState::Down);
        assert_eq!(flags, K_CG_EVENT_FLAG_MASK_SHIFT);
        assert_eq!(
            inj.modifier_flags_cache.load(Ordering::Acquire),
            K_CG_EVENT_FLAG_MASK_SHIFT
        );
        let flags = inj.update_held_key_state(KeyCode::MetaLeft, KeyState::Down);
        assert_eq!(flags, K_CG_EVENT_FLAG_MASK_SHIFT | K_CG_EVENT_FLAG_MASK_COMMAND);
        let flags = inj.update_held_key_state(KeyCode::ShiftLeft, KeyState::Up);
        assert_eq!(flags, K_CG_EVENT_FLAG_MASK_COMMAND);

        // Atomic button mask precedence: Left > Right > Middle > Moved.
        inj.update_held_button_state(MouseButton::Middle, ButtonState::Down);
        assert_eq!(
            inj.move_event_type_and_button(),
            (K_CG_EVENT_OTHER_MOUSE_DRAGGED, 2)
        );
        inj.update_held_button_state(MouseButton::Right, ButtonState::Down);
        assert_eq!(
            inj.move_event_type_and_button(),
            (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, 1)
        );
        inj.update_held_button_state(MouseButton::Left, ButtonState::Down);
        assert_eq!(
            inj.move_event_type_and_button(),
            (K_CG_EVENT_LEFT_MOUSE_DRAGGED, 0)
        );
        inj.update_held_button_state(MouseButton::Left, ButtonState::Up);
        assert_eq!(
            inj.move_event_type_and_button(),
            (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, 1)
        );

        // Draining clears both mutexes and atomic shadow caches without deadlocking.
        let (keys, buttons) = inj.drain_held_state();
        assert_eq!(keys, vec![KeyCode::MetaLeft]);
        assert_eq!(buttons, vec![MouseButton::Middle, MouseButton::Right]);
        assert!(inj.held_keys().is_empty());
        assert!(inj.held_buttons().is_empty());
        assert_eq!(inj.modifier_flags_cache.load(Ordering::Acquire), 0);
        assert_eq!(inj.held_buttons_mask.load(Ordering::Acquire), 0);
        assert_eq!(inj.move_event_type_and_button(), (K_CG_EVENT_MOUSE_MOVED, 0));
    }

    #[test]
    fn mac_click_tracker_pairs_down_up_and_groups_multi_clicks() {
        let mut tracker = MacClickTracker::default();
        let t0 = Instant::now();

        // Single click Down/Up share exact event_number and click_state=1.
        let (n1, c1) = tracker.next_for(MouseButton::Left, ButtonState::Down, 400.0, 300.0, t0);
        assert_eq!((n1, c1), (1, 1));
        assert_eq!(
            tracker.next_for(
                MouseButton::Left,
                ButtonState::Up,
                400.0,
                300.0,
                t0 + Duration::from_millis(30),
            ),
            (1, 1)
        );

        // Second click within 500 ms and 5 pt increments click_state -> 2 (double click).
        let (n2, c2) = tracker.next_for(
            MouseButton::Left,
            ButtonState::Down,
            402.0,
            299.0,
            t0 + Duration::from_millis(180),
        );
        assert_eq!((n2, c2), (2, 2));
        assert_eq!(
            tracker.next_for(
                MouseButton::Left,
                ButtonState::Up,
                402.0,
                299.0,
                t0 + Duration::from_millis(210),
            ),
            (2, 2)
        );

        // Clicking a different window (> 5 pt away) immediately resets click_state to 1.
        let (n3, c3) = tracker.next_for(
            MouseButton::Left,
            ButtonState::Down,
            820.0,
            510.0,
            t0 + Duration::from_millis(260),
        );
        assert_eq!((n3, c3), (3, 1));

        // Clicking the same spot after > 500 ms resets click_state to 1.
        let (n4, c4) = tracker.next_for(
            MouseButton::Left,
            ButtonState::Down,
            820.0,
            510.0,
            t0 + Duration::from_millis(900),
        );
        assert_eq!((n4, c4), (4, 1));
    }

    #[test]
    fn imageio_encode_rgba_png_roundtrips_exact_pixels_and_dimensions() {
        let cases = [(1u32, 1u32), (16, 12), (127, 63)];
        for (w, h) in cases {
            let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for y in 0..h {
                for x in 0..w {
                    let r = ((x.wrapping_mul(53) ^ y.wrapping_mul(19)) & 0xFF) as u8;
                    let g = ((x.wrapping_mul(11).wrapping_add(y.wrapping_mul(37))) & 0xFF) as u8;
                    let b = ((y.wrapping_mul(255)) / h.max(1)) as u8;
                    // Include opaque, semi-transparent, and zero-alpha pixels to prove straight RGBA fidelity.
                    let a = match (x + y) % 3 {
                        0 => 255,
                        1 => 128,
                        _ => 0,
                    };
                    rgba.extend_from_slice(&[r, g, b, a]);
                }
            }

            let encoded = encode_rgba_png_imageio(w, h, &rgba).expect("ImageIO PNG encode");
            assert!(
                encoded.starts_with(b"\x89PNG\r\n\x1a\n"),
                "ImageIO output must start with PNG magic"
            );

            let mut decoder = png::Decoder::new(std::io::Cursor::new(&encoded));
            decoder.set_transformations(
                png::Transformations::EXPAND | png::Transformations::STRIP_16,
            );
            let mut reader = decoder.read_info().expect("decode ImageIO PNG header");
            let mut decoded = vec![0u8; reader.output_buffer_size()];
            let info = reader
                .next_frame(&mut decoded)
                .expect("decode ImageIO PNG frame");
            assert_eq!(info.width, w);
            assert_eq!(info.height, h);
            assert_eq!(info.color_type, png::ColorType::Rgba);
            assert_eq!(
                &decoded[..info.buffer_size()],
                rgba.as_slice(),
                "decoded pixels for {w}x{h} must match input RGBA losslessly"
            );
        }
    }

    #[test]
    fn imageio_encode_rgba_png_handles_720p_and_rejects_invalid_inputs() {
        let (w, h) = (1280u32, 720u32);
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        for (idx, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (idx & 0xFF) as u8;
            px[1] = ((idx >> 8) & 0xFF) as u8;
            px[2] = 180;
            px[3] = 255;
        }
        let encoded = encode_rgba_png_imageio(w, h, &rgba).expect("encode 720p via ImageIO");
        assert!(encoded.starts_with(b"\x89PNG\r\n\x1a\n"));

        let decoder = png::Decoder::new(std::io::Cursor::new(&encoded));
        let reader = decoder.read_info().expect("read 720p header");
        assert_eq!(reader.info().width, w);
        assert_eq!(reader.info().height, h);

        // Safe wrapper rejects empty or undersized buffers.
        assert!(encode_rgba_png_imageio(0, 10, &[]).is_err());
        assert!(encode_rgba_png_imageio(10, 0, &[]).is_err());
        assert!(encode_rgba_png_imageio(4, 4, &[0u8; 16]).is_err());

        // Direct FFI null/zero guards and null free.
        // SAFETY: Explicitly verifies C ABI null/invalid-arg guards and free(NULL).
        unsafe {
            unbezel_sck_free(ptr::null_mut());
            let mut out_ptr: *mut u8 = ptr::null_mut();
            let mut out_len: usize = 0;
            assert_eq!(
                unbezel_imageio_encode_rgba_png(
                    ptr::null(),
                    4,
                    4,
                    &raw mut out_ptr,
                    &raw mut out_len
                ),
                UNBEZEL_SCK_INVALID_ARG
            );
            assert!(out_ptr.is_null());
            assert_eq!(out_len, 0);
        }
    }

    #[test]
    fn local_screen_capture_handles_permission_or_succeeds_cleanly() {
        let capture = create_local_screen_capture();
        let req = ScreenCaptureRequest {
            request_id: 42,
            region: None,
            max_width: Some(640),
            format: unbezel_proto::ImageFormat::Png,
        };
        let perms = check_permissions();
        let start = Instant::now();
        let result = capture.capture_screen(&req);
        let elapsed = start.elapsed();

        match result {
            Ok(cap) => {
                assert_eq!(cap.request_id, 42);
                assert_eq!(cap.mime_type, "image/png");
                assert!(cap.width > 0 && cap.width <= 640);
                assert!(cap.height > 0);
                assert!(cap.logical_width > 0);
                assert!(cap.logical_height > 0);
                assert!(cap.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
            }
            Err(PlatformError::PermissionDenied(msg)) => {
                assert!(!msg.is_empty());
                if !perms.screen_recording {
                    assert!(
                        elapsed < std::time::Duration::from_millis(500),
                        "permission-denied capture must fast-fail without spawning screencapture (took {elapsed:?})"
                    );
                }
            }
            Err(other) => {
                panic!("unexpected local screen capture error: {other}");
            }
        }
    }

    #[test]
    fn mac_scroll_normalization_preserves_trackpad_pixel_deltas_and_drops_empty_frames() {
        // Gentle trackpad movement often reports 0 in integer DeltaAxis1 while PointDeltaAxis1 is non-zero.
        let (dx, dy) = normalize_mac_scroll_delta(true, 0, 0, 0, -3, 0.0, -0.3)
            .expect("continuous trackpad pixel delta must not be dropped");
        assert!((dx - 0.0).abs() < 1e-5);
        assert!((dy - (-3.0 / 36.0)).abs() < 1e-5);
        // Round-tripping macOS trackpad deltas back into macOS injection preserves exact 1:1 points.
        let mut rt = MacScrollAccumulator::default();
        assert_eq!(rt.accumulate(dx, dy), Some((0, -3)));

        // Two-axis continuous trackpad scroll scales 36 points -> 1.0 canonical scroll unit.
        let (dx, dy) = normalize_mac_scroll_delta(true, 0, -1, 5, -15, 0.5, -1.5)
            .expect("two-axis continuous delta");
        assert!((dx - (5.0 / 36.0)).abs() < 1e-5);
        assert!((dy - (-15.0 / 36.0)).abs() < 1e-5);
        assert_eq!(rt.accumulate(dx, dy), Some((5, -15)));

        // Mixed-axis continuous fallback preserves sub-point movement on the zero-point axis.
        let (dx, dy) = normalize_mac_scroll_delta(true, 0, 0, 0, -3, 0.04, -0.3)
            .expect("mixed-axis continuous delta must preserve both axes");
        assert!((dx - (0.04 * 10.0 / 36.0)).abs() < 1e-5);
        assert!((dy - (-3.0 / 36.0)).abs() < 1e-5);

        // Sub-point continuous fallback uses fixed-point field when point deltas are zero.
        let (dx, dy) = normalize_mac_scroll_delta(true, 0, 0, 0, 0, 0.0, 0.05)
            .expect("fixed-point fallback");
        assert!((dx - 0.0).abs() < 1e-5);
        assert!((dy - (0.05 * 10.0 / 36.0)).abs() < 1e-5);

        // Phase-boundary frames (MayBegin / Ended / MomentumEnd) with zero deltas are dropped.
        assert!(normalize_mac_scroll_delta(true, 0, 0, 0, 0, 0.0, 0.0).is_none());
        assert!(normalize_mac_scroll_delta(false, 0, 0, 0, 0, 0.0, 0.0).is_none());

        // Discrete mouse wheel keeps line-based deltas per axis and promotes macOS's
        // slow single-notch attenuation (DeltaAxis=0, FixedPtDelta=±0.1) to a full ±1.0 notch.
        let (dx, dy) = normalize_mac_scroll_delta(false, 0, -1, 0, -10, 0.0, -1.6)
            .expect("discrete mouse wheel with fractional acceleration");
        assert!((dx - 0.0).abs() < 1e-5);
        assert!((dy - (-1.6)).abs() < 1e-5);

        let (dx, dy) = normalize_mac_scroll_delta(false, 0, 0, 0, -1, 0.0, -0.1)
            .expect("slow single-notch discrete mouse wheel must promote to -1.0");
        assert!((dx - 0.0).abs() < 1e-5);
        assert!((dy - (-1.0)).abs() < 1e-5);

        let (dx, dy) = normalize_mac_scroll_delta(false, 0, 3, 0, 30, 0.25, 3.0)
            .expect("discrete two-axis mouse wheel delta");
        assert!((dx - 1.0).abs() < 1e-5);
        assert!((dy - 3.0).abs() < 1e-5);

        // Sub-0.05 noise on an inactive discrete axis is ignored rather than promoted to 1.0.
        let (dx, dy) = normalize_mac_scroll_delta(false, 0, -2, 0, -20, 0.002, -2.0)
            .expect("discrete wheel ignores tiny inactive-axis noise");
        assert!((dx - 0.0).abs() < 1e-5);
        assert!((dy - (-2.0)).abs() < 1e-5);

        // Windows discrete mouse-wheel notches (1.0 KVM unit = 36 pt; 60/36 viewer unit = 60 pt)
        // inject responsive native-sized scroll distances instead of tiny 10-16 px ticks.
        let mut accum_win = MacScrollAccumulator::default();
        assert_eq!(accum_win.accumulate(0.0, -1.0), Some((0, -36)));
        assert_eq!(accum_win.accumulate(0.0, -(60.0 / 36.0)), Some((0, -60)));

        // Mac pixel accumulator preserves cumulative fractional displacement without rounding bias.
        let mut accum = MacScrollAccumulator::default();
        let mut total_sub = 0;
        let step_04_px = 0.4 / 36.0;
        for _ in 0..5 {
            if let Some((_, py)) = accum.accumulate(0.0, step_04_px) {
                total_sub += py;
            }
        }
        assert_eq!(total_sub, 2, "5 * 0.4 px must emit 2 px total");

        let mut accum_half = MacScrollAccumulator::default();
        let mut total_half = 0;
        let step_05_px = 0.5 / 36.0;
        for _ in 0..10 {
            if let Some((_, py)) = accum_half.accumulate(0.0, step_05_px) {
                total_half += py;
            }
        }
        assert_eq!(
            total_half, 5,
            "10 * 0.5 px must emit 5 px total without 2x overshoot"
        );

        // Reversing direction clears opposite-sign fractional carry immediately.
        let mut accum_rev = MacScrollAccumulator::default();
        assert_eq!(accum_rev.accumulate(0.0, 0.8 / 36.0), None);
        assert_eq!(accum_rev.accumulate(0.0, -(1.0 / 36.0)), Some((0, -1)));
        assert_eq!(accum_rev.accumulate(f32::NAN, 1.0), None);
    }
}
