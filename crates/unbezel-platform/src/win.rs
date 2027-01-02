//! Native Windows (Win32) platform backend for `unbezel`.
//!
//! Uses:
//! - Per-Monitor DPI V2 + GDI `HORZSIZE`/`VERTSIZE` for physical millimeter dimensions
//! - `WH_MOUSE_LL` + `WH_KEYBOARD_LL` on a dedicated pump thread with zero-blocking dispatch
//! - `SendInput` with synthetic held-key tracking for stuck-key immunity
//! - Win32 Clipboard (`CF_UNICODETEXT` + `PNG`) with sequence caching, echo suppression, and `WM_CLIPBOARDUPDATE`
//! - Hardware/GDI `HALFTONE` `StretchBlt` direct downsampling before `GetDIBits`
//! - Transparent topmost `WS_EX_ACCEPTFILES` edge strip (`WM_DROPFILES`) for Spatial Shelf drops

#![allow(unsafe_code, clippy::cast_possible_wrap)]

pub(crate) mod app_alert;
pub(crate) mod drag;
pub(crate) mod timer;
pub(crate) mod workspace;

use std::{
    ffi::{OsString, c_void},
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use unbezel_proto::{
    ButtonState, CapturedScreen, DisplaySpec, Edge, KeyCode, KeyState, MouseButton, PayloadOffer,
    ScreenCaptureRequest,
};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, GetDeviceCaps, HALFTONE, HDC,
        HORZSIZE, ReleaseDC, SRCCOPY, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
        VERTSIZE,
    },
    System::{
        DataExchange::{
            AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
            GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
            RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
        },
        LibraryLoader::GetModuleHandleW,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Threading::GetCurrentThreadId,
    },
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
        Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
            KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
            MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
            MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
            MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
        },
        Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP},
        WindowsAndMessaging::{
            CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClassNameW,
            GetCursorPos, GetDesktopWindow, GetForegroundWindow, GetMessageW, GetShellWindow,
            GetSystemMetrics, GetWindowLongW, GetWindowRect, GetWindowTextW, GWL_EXSTYLE,
            GWL_STYLE, HWND_TOPMOST, KBDLLHOOKSTRUCT, LLKHF_EXTENDED,
            LLKHF_INJECTED, LLMHF_INJECTED, LWA_ALPHA, MSG, MSLLHOOKSTRUCT, PostThreadMessageW,
            RegisterClassW, SetCursorPos, SetLayeredWindowAttributes, SetWindowLongW, SetWindowPos,
            SetWindowsHookExW, ShowWindow, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
            SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWNOACTIVATE,
            SWP_NOACTIVATE, TranslateMessage, UnhookWindowsHookEx, WHEEL_DELTA, WH_KEYBOARD_LL,
            WH_MOUSE_LL, WM_CLIPBOARDUPDATE, WM_DROPFILES, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
            WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
            WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
            WNDCLASSW, WS_EX_ACCEPTFILES,
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            WS_POPUP, XBUTTON1, XBUTTON2,
        },
    },
};

use crate::{
    capture::encode_rgba_png,
    error::PlatformError,
    keymap_win::{keycode_to_win_vk, win_vk_to_keycode},
    latency::{
        CaptureDiagnostics, HookDispatcher, HookLatencySnapshot, HookLatencyTracker,
        InjectorDiagnostics,
    },
    traits::{
        ClipboardBackend, EdgeCatcher, InputCapture, InputInjector, LocalClipboardMeta,
        PlatformBundle, PlatformEvent, ScreenCapture,
    },
    win_elevated::{
        AnchorSettleDecision, ConnectElevatedError, DEFAULT_TYPE_CHUNK_UTF16_UNITS,
        ElevatedCaptureClient, ElevatedCapturedFrame, ElevatedCommand, ElevatedPipeClient,
        WinAbsoluteCursor, WindowsElevatedInputStatus, classify_windows_fullscreen,
        compute_win_unlocked_pointer_delta, evaluate_win_anchor_settle,
        is_active_input_desktop_inaccessible as elevated_desktop_inaccessible, is_process_elevated,
        is_scheduled_task_installed, query_windows_service_status, resolve_keybd_scan_and_flags,
        split_utf16_chunks, start_windows_service_and_wait, trigger_ensure_windows_service_uac,
        trigger_remove_windows_service_uac,
    },
};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;
const EDGE_STRIP_PX: i32 = 4;

static ELEVATED_CLIENT: OnceLock<Mutex<Option<Arc<ElevatedPipeClient>>>> = OnceLock::new();
static UIPI_BLOCKED_COUNT: AtomicU64 = AtomicU64::new(0);
static HELPER_FAILED_PREV_SESSIONS: AtomicU64 = AtomicU64::new(0);
static HELPER_OUTDATED: AtomicBool = AtomicBool::new(false);
/// Cached `is_scheduled_task_installed()` state (`0` = unknown, `1` = false, `2` = true) so
/// hot-path/async callers of `elevated_input_status()` never spawn `schtasks.exe`.
static CACHED_TASK_INSTALLED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// Cached `UnbezelInputService` SCM registration & running state (`0` = unknown, `1` = false, `2` = true).
static CACHED_SERVICE_INSTALLED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static CACHED_SERVICE_RUNNING: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn elevated_client_slot() -> &'static Mutex<Option<Arc<ElevatedPipeClient>>> {
    ELEVATED_CLIENT.get_or_init(|| Mutex::new(None))
}

fn active_elevated_client() -> Option<Arc<ElevatedPipeClient>> {
    let guard = elevated_client_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.as_ref().filter(|c| c.is_connected()).cloned()
}

/// Routes an atomic zero-net-displacement absolute wake nudge through the already-connected
/// authorized elevated input helper (e.g. on Secure Desktop `WinSta0\Winlogon` or under UIPI) and
/// waits briefly for a `Ping` barrier confirming execution.
///
/// Returns `Ok(failed_delta)` (`0` = confirmed success; `> 0` = helper injection failed).
pub(crate) fn try_send_elevated_wake_nudge() -> Result<u64, String> {
    let Some(client) = active_elevated_client() else {
        return Err("elevated input helper not connected".to_owned());
    };
    let res = client.send_wake_nudge_verified(Duration::from_millis(250));
    if res.is_err() && !client.is_connected() {
        detach_elevated_client_async();
    }
    res
}

fn total_helper_failed_count() -> u64 {
    let prev = HELPER_FAILED_PREV_SESSIONS.load(Ordering::Relaxed);
    let live = active_elevated_client().map_or(0, |c| c.helper_failed_count());
    prev.saturating_add(live)
}

fn detach_elevated_client(wait_timeout: Duration) -> bool {
    let taken = {
        let mut guard = elevated_client_slot()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.take()
    };
    if let Some(client) = taken {
        HELPER_FAILED_PREV_SESSIONS.fetch_add(client.helper_failed_count(), Ordering::Relaxed);
        client.shutdown_and_wait(wait_timeout)
    } else {
        true
    }
}

/// Detaches the active elevated client in O(1) without blocking the caller's input thread,
/// running worker cancellation & join on a short-lived background disposal thread.
fn detach_elevated_client_async() {
    let taken = {
        let mut guard = elevated_client_slot()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.take()
    };
    if let Some(client) = taken {
        HELPER_FAILED_PREV_SESSIONS.fetch_add(client.helper_failed_count(), Ordering::Relaxed);
        let _ = std::thread::Builder::new()
            .name("unbezel-elevated-detach".to_owned())
            .spawn(move || {
                let _ = client.shutdown_and_wait(Duration::ZERO);
            });
    }
}

/// Connects to the Windows `LocalSystem` input service (`UnbezelInputService`) if installed,
/// falling back seamlessly to the legacy per-SID High-IL scheduled task helper when present.
pub fn connect_elevated_input_helper() -> Result<(), PlatformError> {
    if is_process_elevated() {
        HELPER_OUTDATED.store(false, Ordering::Release);
        return Ok(());
    }
    if let Some(existing) = active_elevated_client()
        && existing.send(&ElevatedCommand::Ping).is_ok()
    {
        HELPER_OUTDATED.store(false, Ordering::Release);
        return Ok(());
    }
    let _ = detach_elevated_client(Duration::from_millis(500));

    let (svc_installed, mut svc_running) = query_windows_service_status();
    CACHED_SERVICE_INSTALLED.store(if svc_installed { 2 } else { 1 }, Ordering::Relaxed);
    if svc_installed && !svc_running {
        svc_running = start_windows_service_and_wait(Duration::from_secs(2));
    }
    CACHED_SERVICE_RUNNING.store(if svc_running { 2 } else { 1 }, Ordering::Relaxed);

    let client = if svc_installed {
        let wait = if svc_running {
            Duration::from_secs(4)
        } else {
            Duration::from_millis(250)
        };
        match ElevatedPipeClient::connect_service(wait) {
            Ok(client) => {
                HELPER_OUTDATED.store(false, Ordering::Release);
                CACHED_SERVICE_RUNNING.store(2, Ordering::Relaxed);
                client
            }
            Err(ConnectElevatedError::Outdated(msg)) => {
                HELPER_OUTDATED.store(true, Ordering::Release);
                return Err(PlatformError::Os(msg));
            }
            Err(ConnectElevatedError::Other(msg)) => {
                return Err(PlatformError::Os(msg));
            }
        }
    } else {
        match ElevatedPipeClient::launch_and_connect() {
            Ok(client) => {
                HELPER_OUTDATED.store(false, Ordering::Release);
                CACHED_TASK_INSTALLED.store(2, Ordering::Relaxed);
                client
            }
            Err(ConnectElevatedError::Outdated(msg)) => {
                HELPER_OUTDATED.store(true, Ordering::Release);
                return Err(PlatformError::Os(msg));
            }
            Err(ConnectElevatedError::Other(msg)) => {
                return Err(PlatformError::Os(msg));
            }
        }
    };

    let mut guard = elevated_client_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = Some(client);
    Ok(())
}

/// Cleanly stops, detaches, and waits briefly for the active Windows elevated input client
/// (falling back to local `SendInput`). Returns `true` iff teardown is confirmed.
pub fn disconnect_elevated_input_helper() -> bool {
    detach_elevated_client(Duration::from_millis(1500))
}

/// Triggers a single UAC prompt to install/update and start `UnbezelInputService` (`LocalSystem`).
pub fn setup_elevated_input_task() -> Result<(), PlatformError> {
    let _ = detach_elevated_client(Duration::from_millis(1500));
    let res = trigger_ensure_windows_service_uac().map_err(PlatformError::Os);
    let (svc_installed, svc_running) = query_windows_service_status();
    CACHED_SERVICE_INSTALLED.store(if svc_installed { 2 } else { 1 }, Ordering::Relaxed);
    CACHED_SERVICE_RUNNING.store(if svc_running { 2 } else { 1 }, Ordering::Relaxed);
    if res.is_ok() {
        HELPER_OUTDATED.store(false, Ordering::Release);
    }
    res
}

/// Triggers a single UAC prompt to stop and uninstall `UnbezelInputService` (plus any legacy tasks).
pub fn remove_elevated_input_task() -> Result<(), PlatformError> {
    let _ = detach_elevated_client(Duration::from_millis(1500));
    let res = trigger_remove_windows_service_uac().map_err(PlatformError::Os);
    let (svc_installed, svc_running) = query_windows_service_status();
    CACHED_SERVICE_INSTALLED.store(if svc_installed { 2 } else { 1 }, Ordering::Relaxed);
    CACHED_SERVICE_RUNNING.store(if svc_running { 2 } else { 1 }, Ordering::Relaxed);
    if res.is_ok() {
        CACHED_TASK_INSTALLED.store(1, Ordering::Relaxed);
        HELPER_OUTDATED.store(false, Ordering::Release);
    }
    res
}

/// Queries Windows SCM (`UnbezelInputService`) and legacy Task Scheduler (`schtasks /Query`) to
/// refresh cached flags, then returns the up-to-date [`WindowsElevatedInputStatus`].
pub fn refresh_elevated_input_status() -> WindowsElevatedInputStatus {
    let (svc_installed, svc_running) = query_windows_service_status();
    CACHED_SERVICE_INSTALLED.store(if svc_installed { 2 } else { 1 }, Ordering::Relaxed);
    CACHED_SERVICE_RUNNING.store(if svc_running { 2 } else { 1 }, Ordering::Relaxed);
    let task_installed = if svc_installed {
        false
    } else {
        is_scheduled_task_installed()
    };
    CACHED_TASK_INSTALLED.store(if task_installed { 2 } else { 1 }, Ordering::Relaxed);
    if !svc_installed && !task_installed {
        HELPER_OUTDATED.store(false, Ordering::Release);
    }
    elevated_input_status()
}

/// Returns current Windows elevated input state without spawning any subprocess (uses cached
/// SCM and Task Scheduler flags refreshed by [`refresh_elevated_input_status`]).
pub fn elevated_input_status() -> WindowsElevatedInputStatus {
    let process_elevated = is_process_elevated();
    let helper_connected = active_elevated_client().is_some();
    let service_installed = CACHED_SERVICE_INSTALLED.load(Ordering::Relaxed) == 2;
    let service_running =
        CACHED_SERVICE_RUNNING.load(Ordering::Relaxed) == 2 || (service_installed && helper_connected);
    let task_installed = CACHED_TASK_INSTALLED.load(Ordering::Relaxed) == 2
        || (!service_installed && helper_connected);
    WindowsElevatedInputStatus {
        supported: true,
        process_elevated,
        service_installed,
        service_running,
        task_installed,
        helper_connected,
        helper_outdated: HELPER_OUTDATED.load(Ordering::Acquire),
        uipi_blocked_count: UIPI_BLOCKED_COUNT.load(Ordering::Relaxed),
        helper_failed_count: total_helper_failed_count(),
    }
}

#[derive(Debug, Default)]
struct PressDragSnapshot {
    press_seq: u64,
    origin_pid: u32,
    origin_tid: u32,
    /// `Some(hwnds)` when sampled before the pointer moved 4 px (`SM_CXDRAG`);
    /// `None` when skipped/unavailable so pre-existing images are never assumed new.
    baseline_drag_images: Option<Vec<usize>>,
}

#[derive(Debug)]
struct HookRuntimeGlobals {
    dispatcher: HookDispatcher,
    clipboard: Arc<WinClipboardBackend>,
    clipboard_notify_tx: mpsc::SyncSender<()>,
    origin: Instant,
    locked: AtomicBool,
    kb_passthrough: AtomicBool,
    awaiting_anchor: AtomicBool,
    shutdown: AtomicBool,
    virt_x: AtomicI32,
    virt_y: AtomicI32,
    virt_w: AtomicI32,
    virt_h: AtomicI32,
    anchor_x: AtomicI32,
    anchor_y: AtomicI32,
    settle_radius: AtomicI32,
    last_x: AtomicI32,
    last_y: AtomicI32,
    has_last: AtomicBool,
    drag_press_seq: AtomicU64,
    drag_down_raw_x: AtomicI32,
    drag_down_raw_y: AtomicI32,
    has_drag_down: AtomicBool,
    press_snapshot: Mutex<PressDragSnapshot>,
    hook_ole_capture_hwnd: AtomicUsize,
    active_edge: AtomicU32, // 0=none, 1=Left, 2=Right, 3=Top, 4=Bottom
    pointer_move_events: AtomicU64,
    pointer_delta_events: AtomicU64,
    anchor_jumps_suppressed: AtomicU64,
}

static HOOK_GLOBALS: OnceLock<Arc<HookRuntimeGlobals>> = OnceLock::new();

/// Queries the full Windows virtual desktop bounding box `(origin_x, origin_y, width, height)`
/// spanning all attached monitors, plus the primary monitor dimensions `(prim_w, prim_h)`.
fn query_virtual_desktop_metrics() -> (i32, i32, u32, u32, u32, u32) {
    // SAFETY: Standard Win32 DPI awareness & read-only display metric queries.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let prim_w = GetSystemMetrics(SM_CXSCREEN).max(1) as u32;
        let prim_h = GetSystemMetrics(SM_CYSCREEN).max(1) as u32;
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw_raw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh_raw = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let vw = if vw_raw > 0 { vw_raw as u32 } else { prim_w };
        let vh = if vh_raw > 0 { vh_raw as u32 } else { prim_h };
        (vx, vy, vw, vh, prim_w, prim_h)
    }
}

pub(crate) fn drawer_screen(mut display: DisplaySpec) -> Option<crate::DrawerScreen> {
    use windows_sys::Win32::UI::{
        HiDpi::GetDpiForSystem,
        WindowsAndMessaging::{SPI_GETWORKAREA, SystemParametersInfoW},
    };
    // SAFETY: SPI_GETWORKAREA writes a single RECT. The global hook reports
    // physical pixels relative to the upper-left of the virtual desktop.
    unsafe {
        let mut area: RECT = std::mem::zeroed();
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut area).cast(), 0) == 0 {
            return None;
        }
        let scale = (GetDpiForSystem() as f32 / 96.0).max(1.0);
        display.pixel_width = (area.right - area.left).max(1) as u32;
        display.pixel_height = (area.bottom - area.top).max(1) as u32;
        display.scale_factor = scale;
        Some(crate::DrawerScreen {
            display,
            logical_origin: (area.left as f32 / scale, area.top as f32 / scale),
            hook_origin: (
                (area.left - GetSystemMetrics(SM_XVIRTUALSCREEN)) as f32,
                (area.top - GetSystemMetrics(SM_YVIRTUALSCREEN)) as f32,
            ),
        })
    }
}

/// Physical monitor bounds relative to the same virtual origin as the input
/// hook. Keep enumeration order so the UI can select the matching CPUI monitor.
#[derive(Clone, Copy, Debug)]
pub struct DragMonitor {
    pub origin: (f32, f32),
    pub size: (f32, f32),
    pub scale: f32,
}

impl DragMonitor {
    pub fn local(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        let (x, y) = (x - self.origin.0, y - self.origin.1);
        ((0.0..self.size.0).contains(&x) && (0.0..self.size.1).contains(&y)).then_some((x, y))
    }
}

/// Called once per drag, outside the low-level hook. Use the physical screen
/// edge for activation even when the taskbar occupies the top of a monitor.
pub fn drag_monitors() -> Vec<DragMonitor> {
    use windows_sys::Win32::{
        Graphics::Gdi::{EnumDisplayMonitors, HMONITOR},
        UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
    };

    unsafe extern "system" fn visit(monitor: HMONITOR, _: HDC, rect: *mut RECT, data: LPARAM) -> i32 {
        // SAFETY: EnumDisplayMonitors supplies live handles and calls us synchronously.
        let (screens, area) = unsafe { (&mut *(data as *mut Vec<DragMonitor>), &*rect) };
        let (mut dx, mut dy) = (96, 96);
        // SAFETY: both DPI outputs are writable for the duration of the query.
        let status = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dx, &raw mut dy) };
        screens.push(DragMonitor {
            origin: (area.left as f32, area.top as f32),
            size: ((area.right - area.left) as f32, (area.bottom - area.top) as f32),
            scale: if status < 0 { 1.0 } else { (dx as f32 / 96.0).max(1.0) },
        });
        1
    }

    let mut screens: Vec<DragMonitor> = Vec::new();
    // SAFETY: screens outlives the synchronous enumeration. Metrics are read-only.
    unsafe {
        EnumDisplayMonitors(ptr::null_mut(), ptr::null(), Some(visit), (&raw mut screens) as LPARAM);
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN) as f32;
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN) as f32;
        for screen in &mut screens {
            screen.origin.0 -= vx;
            screen.origin.1 -= vy;
        }
    }
    screens
}

pub(crate) fn desktop_geometry(display: DisplaySpec) -> Option<crate::DesktopGeometry> {
    let (vx, vy, w, h, pw, ph) = query_virtual_desktop_metrics();
    if (w, h) != (display.pixel_width, display.pixel_height) {
        return None;
    }
    let rects = drag_monitors().into_iter().map(|m| (
        m.origin.0 as i32 + vx, m.origin.1 as i32 + vy, m.size.0 as u32, m.size.1 as u32,
    )).collect();
    let primary = DisplaySpec {
        physical_width_mm: pw as f32 / display.px_per_mm_x(),
        physical_height_mm: ph as f32 / display.px_per_mm_y(),
        ..display
    };
    let mut desktop = crate::DesktopGeometry::from_native(primary, rects)?;
    if (desktop.display.pixel_width, desktop.display.pixel_height) != (w, h) {
        return None;
    }
    desktop.display = display;
    Some(desktop)
}

pub fn pointer_on_monitor() -> Option<(usize, f32, f32)> {
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: the output is a live POINT and the metrics are read-only.
    unsafe {
        if GetCursorPos(&raw mut point) == 0 { return None; }
        point.x -= GetSystemMetrics(SM_XVIRTUALSCREEN);
        point.y -= GetSystemMetrics(SM_YVIRTUALSCREEN);
    }
    drag_monitors().iter().enumerate().find_map(|(i, screen)| {
        screen.local(point.x as f32, point.y as f32).map(|(x, y)| (i, x, y))
    })
}

unsafe fn window_pid(hwnd: HWND) -> Option<u32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    if hwnd.is_null() {
        return None;
    }
    let mut pid = 0;
    // SAFETY: `pid` is a live writable local; `GetWindowThreadProcessId` validates `hwnd`.
    let tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
    (tid != 0 && pid != 0).then_some(pid)
}

unsafe fn is_external_ole_drag_capture(hwnd: HWND, self_pid: u32) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW;
    // SAFETY: `window_pid` validates non-null `hwnd`.
    let Some(pid) = (unsafe { window_pid(hwnd) }) else {
        return false;
    };
    if pid == self_pid {
        return false;
    }
    let mut class_name = [0u16; 32];
    // SAFETY: `class_name` is a writable UTF-16 buffer of its exact element length.
    let len = unsafe { GetClassNameW(hwnd, class_name.as_mut_ptr(), class_name.len() as i32) };
    len > 0 && crate::is_win_ole_drag_capture_class(&class_name[..len as usize])
}

unsafe fn sample_gui_thread(tid: u32, self_pid: u32) -> Option<crate::WindowsCaptureSample> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GUI_INMENUMODE, GUI_INMOVESIZE, GUITHREADINFO, GetGUIThreadInfo,
    };
    let mut info: GUITHREADINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
    // SAFETY: `info` is properly sized and initialized; `GetGUIThreadInfo` is read-only.
    if unsafe { GetGUIThreadInfo(tid, &raw mut info) } == 0 {
        return None;
    }
    // SAFETY: read-only owner PID and class-name inspection on the captured handle.
    let capture_pid = unsafe { window_pid(info.hwndCapture) };
    let capture_is_ole_drag =
        capture_pid.is_some() && unsafe { is_external_ole_drag_capture(info.hwndCapture, self_pid) };
    Some(crate::WindowsCaptureSample {
        menu_or_move_size: info.flags & (GUI_INMENUMODE | GUI_INMOVESIZE) != 0,
        capture_pid,
        capture_is_ole_drag,
    })
}

unsafe fn verify_live_ole_drag_capture(hwnd: HWND, self_pid: u32) -> Option<u32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GUI_INMENUMODE, GUI_INMOVESIZE, GUITHREADINFO, GetGUIThreadInfo, GetWindowThreadProcessId,
    };
    if hwnd.is_null() {
        return None;
    }
    let mut pid = 0;
    // SAFETY: `pid` is a live writable local; `GetWindowThreadProcessId` validates `hwnd`.
    let tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
    if tid == 0 || pid == 0 || pid == self_pid {
        return None;
    }
    let mut info: GUITHREADINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
    // SAFETY: live verification ensures stale WinEvent capture handles never false-trigger.
    if unsafe { GetGUIThreadInfo(tid, &raw mut info) } == 0
        || info.flags & (GUI_INMENUMODE | GUI_INMOVESIZE) != 0
        || info.hwndCapture != hwnd
    {
        return None;
    }
    unsafe { is_external_ole_drag_capture(hwnd, self_pid) }.then_some(pid)
}

/// Collects all visible external Shell `SysDragImage` top-level windows `(hwnd, pid)`.
unsafe fn visible_external_drag_images(self_pid: u32) -> Vec<(usize, u32)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowExW, IsWindowVisible};
    // Static NUL-terminated UTF-16 class name for the Windows Shell drag ghost window.
    const SYS_DRAG_IMAGE: [u16; 13] = [
        b'S' as u16,
        b'y' as u16,
        b's' as u16,
        b'D' as u16,
        b'r' as u16,
        b'a' as u16,
        b'g' as u16,
        b'I' as u16,
        b'm' as u16,
        b'a' as u16,
        b'g' as u16,
        b'e' as u16,
        0,
    ];
    let mut after: HWND = ptr::null_mut();
    let mut out = Vec::new();
    for _ in 0..8 {
        // SAFETY: `SYS_DRAG_IMAGE` is a static NUL-terminated UTF-16 class name.
        let hwnd = unsafe {
            FindWindowExW(
                ptr::null_mut(),
                after,
                SYS_DRAG_IMAGE.as_ptr(),
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            break;
        }
        after = hwnd;
        // SAFETY: read-only visibility and owner PID queries on an existing top-level HWND.
        if unsafe { IsWindowVisible(hwnd) } != 0
            && let Some(pid) = unsafe { window_pid(hwnd) }
            && pid != self_pid
        {
            out.push((hwnd as usize, pid));
        }
    }
    out
}

/// Finds a visible external Shell `SysDragImage` window, preferring one absent from a
/// reliably sampled `baseline` (`Some(known)`). When `baseline` is `None` (unavailable),
/// images are never marked as newly created.
unsafe fn find_visible_external_drag_image(
    self_pid: u32,
    baseline: Option<&[usize]>,
) -> Option<(u32, bool)> {
    // SAFETY: `visible_external_drag_images` performs read-only win32k window queries.
    let images = unsafe { visible_external_drag_images(self_pid) };
    crate::select_visible_drag_image(&images, baseline)
}

/// Snapshots press-origin window identity and all pre-existing `SysDragImage` handles
/// immediately after a left mouse-down, outside the low-level mouse hook.
pub fn prepare_external_drag_probe() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowThreadProcessId, WindowFromPoint,
    };
    let Some(g) = HOOK_GLOBALS.get() else {
        return;
    };
    if !g.has_drag_down.load(Ordering::Acquire) {
        return;
    }
    let press_seq = g.drag_press_seq.load(Ordering::Acquire);
    let down_pt = POINT {
        x: g.drag_down_raw_x.load(Ordering::Relaxed),
        y: g.drag_down_raw_y.load(Ordering::Relaxed),
    };
    let self_pid = std::process::id();
    // SAFETY: read-only win32k window-tree and cursor-position queries outside the hook.
    let (origin_pid, origin_tid, baseline_drag_images) = unsafe {
        let mut origin_pid = 0;
        let mut origin_tid = 0;
        let origin = WindowFromPoint(down_pt);
        if !origin.is_null() {
            origin_tid = GetWindowThreadProcessId(origin, &raw mut origin_pid);
        }
        // Only treat the baseline as reliably sampled before the pointer passes the 4 px
        // drag-detect threshold; otherwise store `None` (unavailable) instead of empty.
        let mut cur = POINT { x: 0, y: 0 };
        let baseline = if GetCursorPos(&raw mut cur) != 0
            && (cur.x - down_pt.x).abs() < 4
            && (cur.y - down_pt.y).abs() < 4
        {
            Some(
                visible_external_drag_images(self_pid)
                    .into_iter()
                    .map(|(hwnd, _)| hwnd)
                    .collect(),
            )
        } else {
            None
        };
        (origin_pid, origin_tid, baseline)
    };
    let mut snap = g
        .press_snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if g.drag_press_seq.load(Ordering::Acquire) == press_seq {
        *snap = PressDragSnapshot {
            press_seq,
            origin_pid,
            origin_tid,
            baseline_drag_images,
        };
    }
}

/// Windows exposes the OLE data object only to the actual drop target. Require an
/// active external OLE drag-and-drop session (`ole32!DoDragDrop` captures its
/// private `CLIPBRDWNDCLASS` window) or a correlated Shell `SysDragImage`, so
/// ordinary drags like text selection, scrollbars, or window moves never
/// summon the drawer.
pub fn external_drag_candidate() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowThreadProcessId, WindowFromPoint,
    };
    let self_pid = std::process::id();
    // SAFETY: read-only win32k queries on GUI threads and top-level windows, outside the hook.
    unsafe {
        let foreground = sample_gui_thread(0, self_pid);
        let foreground_window_pid = window_pid(GetForegroundWindow());

        let (press_origin_pid, press_origin_tid, baseline_drag_images, hook_ole_hwnd) =
            if let Some(g) = HOOK_GLOBALS.get() {
                let press_seq = g.drag_press_seq.load(Ordering::Acquire);
                let (mut origin_pid, mut origin_tid, baseline) = {
                    let snap = g
                        .press_snapshot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if snap.press_seq == press_seq && press_seq != 0 {
                        (
                            snap.origin_pid,
                            snap.origin_tid,
                            snap.baseline_drag_images.clone(),
                        )
                    } else {
                        (0, 0, None)
                    }
                };
                if origin_pid == 0
                    && origin_tid == 0
                    && g.has_drag_down.load(Ordering::Acquire)
                {
                    let down_pt = POINT {
                        x: g.drag_down_raw_x.load(Ordering::Relaxed),
                        y: g.drag_down_raw_y.load(Ordering::Relaxed),
                    };
                    let origin = WindowFromPoint(down_pt);
                    if !origin.is_null() {
                        origin_tid = GetWindowThreadProcessId(origin, &raw mut origin_pid);
                    }
                }
                (
                    (origin_pid != 0).then_some(origin_pid),
                    origin_tid,
                    baseline,
                    g.hook_ole_capture_hwnd.load(Ordering::Acquire) as HWND,
                )
            } else {
                (None, 0, None, ptr::null_mut())
            };

        let press_origin = if press_origin_tid != 0
            && foreground.is_none_or(|fg| fg.capture_pid.is_none())
        {
            sample_gui_thread(press_origin_tid, self_pid)
        } else {
            None
        };

        let observed_ole_capture_pid = verify_live_ole_drag_capture(hook_ole_hwnd, self_pid);
        let (visible_drag_image_pid, drag_image_is_new) = match find_visible_external_drag_image(
            self_pid,
            baseline_drag_images.as_deref(),
        ) {
            Some((pid, is_new)) => (Some(pid), is_new),
            None => (None, false),
        };

        crate::classify_windows_external_drag(&crate::WindowsDragProbe {
            self_pid,
            foreground,
            foreground_window_pid,
            press_origin_pid,
            press_origin,
            observed_ole_capture_pid,
            visible_drag_image_pid,
            drag_image_is_new,
        })
    }
}

/// Queries the Windows virtual desktop pixel resolution and proportionally scaled physical
/// millimeter dimensions via Win32 GDI so multi-monitor setups never false-trigger edge crosses
/// between local monitors.
pub fn query_primary_display() -> DisplaySpec {
    let (_vx, _vy, vw, vh, prim_w, prim_h) = query_virtual_desktop_metrics();
    // SAFETY: Standard Win32 read-only GDI physical size query on desktop DC.
    let (phys_w, phys_h) = unsafe {
        let hdc = GetDC(ptr::null_mut());
        if hdc.is_null() {
            (0, 0)
        } else {
            let w = GetDeviceCaps(hdc, HORZSIZE as i32);
            let h = GetDeviceCaps(hdc, VERTSIZE as i32);
            ReleaseDC(ptr::null_mut(), hdc);
            (w, h)
        }
    };

    let primary = if phys_w > 50 && phys_h > 50 {
        DisplaySpec {
            pixel_width: prim_w,
            pixel_height: prim_h,
            physical_width_mm: phys_w as f32,
            physical_height_mm: phys_h as f32,
            scale_factor: 1.0,
        }
    } else {
        DisplaySpec::from_diagonal_inches(prim_w, prim_h, 27.0, 1.0)
    };

    let scale_w = (vw as f32) / (prim_w.max(1) as f32);
    let scale_h = (vh as f32) / (prim_h.max(1) as f32);
    DisplaySpec {
        pixel_width: vw,
        pixel_height: vh,
        physical_width_mm: (primary.physical_width_mm * scale_w).max(50.0),
        physical_height_mm: (primary.physical_height_mm * scale_h).max(50.0),
        scale_factor: 1.0,
    }
}

/// Starts the native Windows capture hooks, injector, clipboard backend, and edge catcher.
pub fn start_windows_platform() -> Result<PlatformBundle, PlatformError> {
    let _ = refresh_elevated_input_status();
    let (virt_x, virt_y, virt_w, virt_h, prim_w, prim_h) = query_virtual_desktop_metrics();
    let display = query_primary_display();
    let (tx, rx) = mpsc::sync_channel(4096);
    let tracker = Arc::new(HookLatencyTracker::new());
    let dispatcher = HookDispatcher::new(tx, tracker);

    let clipboard = Arc::new(WinClipboardBackend::new());
    let (clipboard_notify_tx, clipboard_notify_rx) = mpsc::sync_channel::<()>(1);

    // Pin hardware cursor anchor inside the primary monitor center `(prim_w/2, prim_h/2)` so it is
    // always on a real monitor even in asymmetric/L-shaped multi-monitor topologies.
    let settle_radius = ((prim_w.min(prim_h) as i32) / 6).clamp(96, 200);
    let globals = Arc::new(HookRuntimeGlobals {
        dispatcher,
        clipboard: Arc::clone(&clipboard),
        clipboard_notify_tx,
        origin: Instant::now(),
        locked: AtomicBool::new(false),
        kb_passthrough: AtomicBool::new(false),
        awaiting_anchor: AtomicBool::new(false),
        shutdown: AtomicBool::new(false),
        virt_x: AtomicI32::new(virt_x),
        virt_y: AtomicI32::new(virt_y),
        virt_w: AtomicI32::new(virt_w as i32),
        virt_h: AtomicI32::new(virt_h as i32),
        anchor_x: AtomicI32::new((prim_w / 2) as i32),
        anchor_y: AtomicI32::new((prim_h / 2) as i32),
        settle_radius: AtomicI32::new(settle_radius),
        last_x: AtomicI32::new(0),
        last_y: AtomicI32::new(0),
        has_last: AtomicBool::new(false),
        drag_press_seq: AtomicU64::new(0),
        drag_down_raw_x: AtomicI32::new(0),
        drag_down_raw_y: AtomicI32::new(0),
        has_drag_down: AtomicBool::new(false),
        press_snapshot: Mutex::new(PressDragSnapshot::default()),
        hook_ole_capture_hwnd: AtomicUsize::new(0),
        active_edge: AtomicU32::new(0),
        pointer_move_events: AtomicU64::new(0),
        pointer_delta_events: AtomicU64::new(0),
        anchor_jumps_suppressed: AtomicU64::new(0),
    });

    if HOOK_GLOBALS.set(Arc::clone(&globals)).is_err() {
        return Err(PlatformError::Os(
            "Windows global input hook already initialized in this process".to_owned(),
        ));
    }

    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(u32, isize), String>>(1);
    let pump_globals = Arc::clone(&globals);
    let screen_w = virt_w as i32;
    let screen_h = virt_h as i32;

    std::thread::Builder::new()
        .name("unbezel-win-hooks".to_owned())
        .spawn(move || {
            run_win_message_pump(&pump_globals, virt_x, virt_y, screen_w, screen_h, &ready_tx);
        })
        .map_err(|e| PlatformError::Os(format!("spawn win hook thread failed: {e}")))?;

    let (thread_id, edge_hwnd_raw) = ready_rx
        .recv()
        .map_err(|_| PlatformError::Os("win hook thread exited before ready".to_owned()))?
        .map_err(PlatformError::Os)?;

    // Background worker that inspects Win32 clipboard metadata off the low-level hook pump thread
    // whenever `WM_CLIPBOARDUPDATE` fires, preventing any cross-process clipboard IPC stall.
    let cb_globals = Arc::clone(&globals);
    std::thread::Builder::new()
        .name("unbezel-win-cb".to_owned())
        .spawn(move || run_clipboard_notify_worker(&cb_globals, &clipboard_notify_rx))
        .ok();

    // Background poller for foreground app name & fullscreen state (lightweight, every 200ms).
    let fg_globals = Arc::clone(&globals);
    let prim_w_i32 = prim_w as i32;
    let prim_h_i32 = prim_h as i32;
    std::thread::Builder::new()
        .name("unbezel-win-fg".to_owned())
        .spawn(move || poll_foreground_app(&fg_globals, prim_w_i32, prim_h_i32))
        .ok();

    let capture = Arc::new(WinInputCapture {
        globals: Arc::clone(&globals),
        pump_thread_id: thread_id,
    });
    let injector = Arc::new(WinInputInjector::new(display, virt_x, virt_y));
    let edge_catcher = Arc::new(WinEdgeCatcher {
        globals,
        hwnd_raw: edge_hwnd_raw,
        virt_x,
        virt_y,
        screen_w,
        screen_h,
    });

    Ok(PlatformBundle {
        capture,
        injector,
        clipboard,
        edge_catcher,
        screen_capture: Arc::new(WinScreenCapture),
        events: rx,
    })
}

fn run_win_message_pump(
    _globals: &Arc<HookRuntimeGlobals>,
    virt_x: i32,
    virt_y: i32,
    screen_w: i32,
    screen_h: i32,
    ready_tx: &mpsc::SyncSender<Result<(u32, isize), String>>,
) {
    // SAFETY: Installs Win32 low-level hooks and creates a hidden transparent drop-target
    // window on this dedicated message-loop thread; unhooks cleanly before exit.
    unsafe {
        let tid = GetCurrentThreadId();
        let hmod = GetModuleHandleW(ptr::null());
        let mouse_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), hmod, 0);
        if mouse_hook.is_null() {
            let _ = ready_tx.send(Err("SetWindowsHookExW(WH_MOUSE_LL) failed".to_owned()));
            return;
        }
        let kb_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), hmod, 0);
        if kb_hook.is_null() {
            UnhookWindowsHookEx(mouse_hook);
            let _ = ready_tx.send(Err("SetWindowsHookExW(WH_KEYBOARD_LL) failed".to_owned()));
            return;
        }

        let capture_event_hook = {
            use windows_sys::Win32::UI::{
                Accessibility::SetWinEventHook,
                WindowsAndMessaging::{
                    EVENT_SYSTEM_CAPTUREEND, EVENT_SYSTEM_CAPTURESTART, WINEVENT_OUTOFCONTEXT,
                    WINEVENT_SKIPOWNPROCESS,
                },
            };
            SetWinEventHook(
                EVENT_SYSTEM_CAPTURESTART,
                EVENT_SYSTEM_CAPTUREEND,
                ptr::null_mut(),
                Some(win_event_capture_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };

        let edge_hwnd = create_edge_catcher_window(hmod, virt_x, virt_y, screen_w, screen_h);
        let clipboard_listener_registered =
            !edge_hwnd.is_null() && AddClipboardFormatListener(edge_hwnd) != 0;
        let _ = ready_tx.send(Ok((tid, edge_hwnd as isize)));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }

        if !capture_event_hook.is_null() {
            windows_sys::Win32::UI::Accessibility::UnhookWinEvent(capture_event_hook);
        }
        if !edge_hwnd.is_null() {
            if clipboard_listener_registered {
                let _ = RemoveClipboardFormatListener(edge_hwnd);
            }
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(edge_hwnd);
        }
        UnhookWindowsHookEx(kb_hook);
        UnhookWindowsHookEx(mouse_hook);
    }
}

unsafe extern "system" fn win_event_capture_proc(
    _hook: windows_sys::Win32::UI::Accessibility::HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EVENT_SYSTEM_CAPTUREEND, EVENT_SYSTEM_CAPTURESTART,
    };
    let Some(g) = HOOK_GLOBALS.get() else {
        return;
    };
    match event {
        EVENT_SYSTEM_CAPTURESTART => {
            let self_pid = std::process::id();
            // SAFETY: out-of-context read-only PID/class check on the pump thread.
            if unsafe { is_external_ole_drag_capture(hwnd, self_pid) } {
                g.hook_ole_capture_hwnd
                    .store(hwnd as usize, Ordering::Release);
                if g.has_drag_down.load(Ordering::Acquire) {
                    g.dispatcher
                        .dispatch_unmeasured(PlatformEvent::ExternalDragStarted);
                }
            } else {
                g.hook_ole_capture_hwnd.store(0, Ordering::Release);
            }
        }
        EVENT_SYSTEM_CAPTUREEND
            if hwnd.is_null()
                || g.hook_ole_capture_hwnd.load(Ordering::Acquire) == hwnd as usize =>
        {
            g.hook_ole_capture_hwnd.store(0, Ordering::Release);
        }
        _ => {}
    }
}

#[allow(clippy::too_many_lines)]
unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0
        && let Some(g) = HOOK_GLOBALS.get()
    {
        // SAFETY: `lparam` points to a valid `MSLLHOOKSTRUCT` when `code >= 0`.
        let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if (info.flags & LLMHF_INJECTED) == 0 {
            let _callback_timer = g.dispatcher.measure_callback();
            let now_ms = g.origin.elapsed().as_millis() as u64;
            let locked = g.locked.load(Ordering::Acquire);
            let msg = wparam as u32;

            match msg {
                WM_MOUSEMOVE => {
                    let raw_x = info.pt.x;
                    let raw_y = info.pt.y;
                    if locked {
                        let ax = g.anchor_x.load(Ordering::Relaxed);
                        let ay = g.anchor_y.load(Ordering::Relaxed);
                        let mut awaiting = g.awaiting_anchor.load(Ordering::Acquire);
                        let cursor_at_anchor = if awaiting {
                            let mut cur = POINT { x: 0, y: 0 };
                            // SAFETY: Read-only Win32 cursor coordinate check while waiting for anchor warp.
                            unsafe {
                                GetCursorPos(&raw mut cur) != 0 && cur.x == ax && cur.y == ay
                            }
                        } else {
                            true
                        };
                        let decision = evaluate_win_anchor_settle(
                            &mut awaiting,
                            cursor_at_anchor,
                            raw_x,
                            raw_y,
                            ax,
                            ay,
                            g.settle_radius.load(Ordering::Relaxed),
                        );
                        if !awaiting {
                            g.awaiting_anchor.store(false, Ordering::Release);
                        }
                        match decision {
                            AnchorSettleDecision::SuppressAndRepin => {
                                g.anchor_jumps_suppressed.fetch_add(1, Ordering::Relaxed);
                                // SAFETY: Ensures hardware cursor settles at neutral center anchor before emitting deltas.
                                unsafe {
                                    SetCursorPos(ax, ay);
                                }
                            }
                            AnchorSettleDecision::EmitDelta { dx, dy } => {
                                if dx != 0 || dy != 0 {
                                    g.pointer_delta_events.fetch_add(1, Ordering::Relaxed);
                                    g.dispatcher.dispatch_unmeasured(PlatformEvent::PointerDelta {
                                        dx_px: dx as f32,
                                        dy_px: dy as f32,
                                        now_ms,
                                    });
                                    // SAFETY: Keeps hardware cursor pinned near anchor while locked.
                                    unsafe {
                                        SetCursorPos(ax, ay);
                                    }
                                }
                            }
                        }
                        return 1;
                    }
                    let vx = g.virt_x.load(Ordering::Relaxed);
                    let vy = g.virt_y.load(Ordering::Relaxed);
                    let vw = g.virt_w.load(Ordering::Relaxed);
                    let vh = g.virt_h.load(Ordering::Relaxed);
                    let x = raw_x - vx;
                    let y = raw_y - vy;
                    let mut cur = POINT { x: 0, y: 0 };
                    // SAFETY: Read-only Win32 query for the pre-move OS-clamped cursor position.
                    let cur_rel = unsafe {
                        (GetCursorPos(&raw mut cur) != 0).then_some((cur.x - vx, cur.y - vy))
                    };
                    let prev_last = if g.has_last.swap(true, Ordering::Relaxed) {
                        Some((
                            g.last_x.load(Ordering::Relaxed),
                            g.last_y.load(Ordering::Relaxed),
                        ))
                    } else {
                        None
                    };
                    let ((dx, dy), (clamped_x, clamped_y)) =
                        compute_win_unlocked_pointer_delta(x, y, cur_rel, prev_last, vw, vh);
                    g.last_x.store(clamped_x, Ordering::Relaxed);
                    g.last_y.store(clamped_y, Ordering::Relaxed);
                    g.pointer_move_events.fetch_add(1, Ordering::Relaxed);
                    g.dispatcher
                        .dispatch_unmeasured(PlatformEvent::PointerMove {
                            x_px: clamped_x as f32,
                            y_px: clamped_y as f32,
                            dx_px: dx,
                            dy_px: dy,
                            now_ms,
                        });
                }
                WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
                | WM_MBUTTONUP => {
                    // Anchor the first delta at the press, even when there was no
                    // preceding WM_MOUSEMOVE (or the first move reaches the edge).
                    if msg == WM_LBUTTONDOWN && !locked {
                        let vw = g.virt_w.load(Ordering::Relaxed);
                        let vh = g.virt_h.load(Ordering::Relaxed);
                        let x = (info.pt.x - g.virt_x.load(Ordering::Relaxed))
                            .clamp(0, vw.saturating_sub(1).max(0));
                        let y = (info.pt.y - g.virt_y.load(Ordering::Relaxed))
                            .clamp(0, vh.saturating_sub(1).max(0));
                        g.last_x.store(x, Ordering::Relaxed);
                        g.last_y.store(y, Ordering::Relaxed);
                        g.has_last.store(true, Ordering::Relaxed);
                        g.drag_down_raw_x.store(info.pt.x, Ordering::Relaxed);
                        g.drag_down_raw_y.store(info.pt.y, Ordering::Relaxed);
                        g.hook_ole_capture_hwnd.store(0, Ordering::Release);
                        g.drag_press_seq.fetch_add(1, Ordering::AcqRel);
                        g.has_drag_down.store(true, Ordering::Release);
                    } else if msg == WM_LBUTTONUP {
                        g.has_drag_down.store(false, Ordering::Release);
                        g.hook_ole_capture_hwnd.store(0, Ordering::Release);
                    }
                    let (button, state) = match msg {
                        WM_LBUTTONDOWN => (MouseButton::Left, ButtonState::Down),
                        WM_LBUTTONUP => (MouseButton::Left, ButtonState::Up),
                        WM_RBUTTONDOWN => (MouseButton::Right, ButtonState::Down),
                        WM_RBUTTONUP => (MouseButton::Right, ButtonState::Up),
                        WM_MBUTTONDOWN => (MouseButton::Middle, ButtonState::Down),
                        _ => (MouseButton::Middle, ButtonState::Up),
                    };
                    g.dispatcher
                        .dispatch_unmeasured(PlatformEvent::MouseButton { button, state });
                    if locked {
                        return 1;
                    }
                }
                WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                    let raw_delta = ((info.mouseData >> 16) as i16) as f32 / WHEEL_DELTA as f32;
                    let (dx, dy) = if msg == WM_MOUSEWHEEL {
                        (0.0, raw_delta)
                    } else {
                        (raw_delta, 0.0)
                    };
                    g.dispatcher
                        .dispatch_unmeasured(PlatformEvent::Scroll { dx, dy, now_ms });
                    if locked {
                        return 1;
                    }
                }
                _ => {}
            }
        }
    }
    // SAFETY: Chains unprocessed hook event to the next registered Windows hook.
    unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0
        && let Some(g) = HOOK_GLOBALS.get()
    {
        // SAFETY: `lparam` points to a valid `KBDLLHOOKSTRUCT` when `code >= 0`.
        let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        if (info.flags & LLKHF_INJECTED) == 0 {
            let msg = wparam as u32;
            let state = match msg {
                WM_KEYDOWN | WM_SYSKEYDOWN => Some(KeyState::Down),
                WM_KEYUP | WM_SYSKEYUP => Some(KeyState::Up),
                _ => None,
            };
            if let Some(state) = state {
                let _callback_timer = g.dispatcher.measure_callback();
                let extended = (info.flags & LLKHF_EXTENDED) != 0;
                let key = win_vk_to_keycode(info.vkCode as u16, extended);
                let now_ms = g.origin.elapsed().as_millis() as u64;
                g.dispatcher.dispatch_unmeasured(PlatformEvent::Key {
                    code: key,
                    state,
                    now_ms,
                });
                if g.locked.load(Ordering::Acquire) || g.kb_passthrough.load(Ordering::Acquire) {
                    return 1;
                }
            }
        }
    }
    // SAFETY: Chains unprocessed hook event to the next registered Windows hook.
    unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

unsafe fn create_edge_catcher_window(
    hmod: *mut core::ffi::c_void,
    virt_x: i32,
    virt_y: i32,
    screen_w: i32,
    screen_h: i32,
) -> HWND {
    let class_name: Vec<u16> = "UnbezelEdgeCatcher\0".encode_utf16().collect();
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(edge_catcher_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hmod,
        hIcon: ptr::null_mut(),
        hCursor: ptr::null_mut(),
        hbrBackground: ptr::null_mut(),
        lpszMenuName: ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    // SAFETY: Registers a private window class and creates a hidden layered edge strip window.
    unsafe {
        RegisterClassW(&raw const wc);
        let ex_style = WS_EX_LAYERED
            | WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE
            | WS_EX_TRANSPARENT
            | WS_EX_ACCEPTFILES;
        let hwnd = CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            ptr::null(),
            WS_POPUP,
            virt_x + screen_w - EDGE_STRIP_PX,
            virt_y,
            EDGE_STRIP_PX,
            screen_h,
            ptr::null_mut(),
            ptr::null_mut(),
            hmod,
            ptr::null(),
        );
        if !hwnd.is_null() {
            SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA);
            DragAcceptFiles(hwnd, 1);
            ShowWindow(hwnd, SW_HIDE);
        }
        hwnd
    }
}

unsafe extern "system" fn edge_catcher_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        // Strictly non-blocking wake on the low-level hook pump thread; clipboard metadata
        // inspection runs on `unbezel-win-cb` so delayed-render IPC can never stall hooks.
        if let Some(g) = HOOK_GLOBALS.get() {
            let _ = g.clipboard_notify_tx.try_send(());
        }
        return 0;
    }
    if msg == WM_DROPFILES
        && let Some(g) = HOOK_GLOBALS.get()
    {
        let hdrop = wparam as HDROP;
        let mut paths = Vec::new();
        // SAFETY: Queries standard Win32 `WM_DROPFILES` handle and releases it via `DragFinish`.
        unsafe {
            let count = DragQueryFileW(hdrop, u32::MAX, ptr::null_mut(), 0);
            for idx in 0..count {
                let len = DragQueryFileW(hdrop, idx, ptr::null_mut(), 0);
                if len > 0 {
                    let mut buf = vec![0u16; (len + 1) as usize];
                    let written = DragQueryFileW(hdrop, idx, buf.as_mut_ptr(), len + 1);
                    if written > 0 {
                        let os = OsString::from_wide(&buf[..written as usize]);
                        paths.push(PathBuf::from(os));
                    }
                }
            }
            DragFinish(hdrop);
        }
        if !paths.is_empty() {
            let edge = match g.active_edge.load(Ordering::Relaxed) {
                1 => Edge::Left,
                3 => Edge::Top,
                4 => Edge::Bottom,
                _ => Edge::Right,
            };
            g.dispatcher.dispatch_unmeasured(PlatformEvent::EdgeFilesDropped {
                edge,
                paths,
                now_ms: g.origin.elapsed().as_millis() as u64,
            });
        }
        return 0;
    }
    // SAFETY: Standard Win32 default window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn run_clipboard_notify_worker(
    globals: &Arc<HookRuntimeGlobals>,
    notify_rx: &mpsc::Receiver<()>,
) {
    let mut last_emitted_seq: Option<u64> = globals
        .clipboard
        .read_local_meta()
        .ok()
        .flatten()
        .map(|m| m.sequence);
    while !globals.shutdown.load(Ordering::Acquire) {
        match notify_rx.recv_timeout(Duration::from_millis(250)) {
            Ok(()) => {
                if globals.shutdown.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(Some(meta)) = globals.clipboard.read_local_meta()
                    && last_emitted_seq != Some(meta.sequence)
                {
                    last_emitted_seq = Some(meta.sequence);
                    globals
                        .dispatcher
                        .dispatch_unmeasured(PlatformEvent::ClipboardChanged {
                            sequence: meta.sequence,
                            mime_types: meta.mime_types,
                            total_bytes: meta.total_bytes,
                        });
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn poll_foreground_app(globals: &Arc<HookRuntimeGlobals>, screen_w: i32, screen_h: i32) {
    let mut last_title: Option<String> = None;
    let mut last_fullscreen = false;

    while !globals.shutdown.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(200));
        if globals.shutdown.load(Ordering::Acquire) {
            break;
        }
        // SAFETY: Read-only Win32 foreground window title & bounding rect inspection.
        let (title, fullscreen) = unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_null() {
                (None, false)
            } else {
                let mut buf = [0u16; 256];
                let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
                let name = if len > 0 {
                    Some(String::from_utf16_lossy(&buf[..len as usize]))
                } else {
                    None
                };
                let mut rect: RECT = std::mem::zeroed();
                let fs = if GetWindowRect(hwnd, &raw mut rect) != 0 {
                    let is_shell_or_desktop =
                        hwnd == GetShellWindow() || hwnd == GetDesktopWindow();
                    let mut class_buf = [0u16; 128];
                    let class_len =
                        GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
                    let class_name = if class_len > 0 {
                        String::from_utf16_lossy(&class_buf[..class_len as usize])
                    } else {
                        String::new()
                    };
                    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
                    classify_windows_fullscreen(
                        (rect.left, rect.top, rect.right, rect.bottom),
                        screen_w,
                        screen_h,
                        &class_name,
                        style,
                        is_shell_or_desktop,
                    )
                } else {
                    false
                };
                (name, fs)
            }
        };

        if title != last_title || fullscreen != last_fullscreen {
            last_title.clone_from(&title);
            last_fullscreen = fullscreen;
            globals
                .dispatcher
                .dispatch_unmeasured(PlatformEvent::ForegroundApp {
                    app_name: title,
                    fullscreen,
                });
        }
    }
}

#[derive(Debug)]
struct WinInputCapture {
    globals: Arc<HookRuntimeGlobals>,
    pump_thread_id: u32,
}

impl Drop for WinInputCapture {
    fn drop(&mut self) {
        self.globals.shutdown.store(true, Ordering::Release);
        let _ = self.globals.clipboard_notify_tx.try_send(());
        // SAFETY: Signals the dedicated Win32 message-pump thread to unhook and exit cleanly.
        unsafe {
            PostThreadMessageW(self.pump_thread_id, WM_QUIT, 0, 0);
        }
    }
}

impl InputCapture for WinInputCapture {
    fn set_capture_locked(&self, locked: bool) -> Result<(), PlatformError> {
        if locked {
            let (vx, vy, vw, vh, prim_w, prim_h) = query_virtual_desktop_metrics();
            let ax = (prim_w / 2) as i32;
            let ay = (prim_h / 2) as i32;
            let radius = ((prim_w.min(prim_h) as i32) / 6).clamp(96, 200);
            self.globals.virt_x.store(vx, Ordering::Relaxed);
            self.globals.virt_y.store(vy, Ordering::Relaxed);
            self.globals.virt_w.store(vw as i32, Ordering::Relaxed);
            self.globals.virt_h.store(vh as i32, Ordering::Relaxed);
            self.globals.anchor_x.store(ax, Ordering::Relaxed);
            self.globals.anchor_y.store(ay, Ordering::Relaxed);
            self.globals.settle_radius.store(radius, Ordering::Relaxed);
            // Arm anchor settle guard BEFORE flipping `locked = true` so pre-warp edge events
            // never emit a giant spurious `raw_x - anchor_x` jump into the remote peer.
            self.globals.awaiting_anchor.store(true, Ordering::Release);
            self.globals.has_drag_down.store(false, Ordering::Release);
            self.globals.hook_ole_capture_hwnd.store(0, Ordering::Release);
            self.globals.kb_passthrough.store(false, Ordering::Release);
            self.globals.locked.store(true, Ordering::Release);
            // SAFETY: Moves local cursor to neutral center anchor while capturing remote deltas.
            unsafe {
                SetCursorPos(ax, ay);
            }
        } else {
            self.globals.awaiting_anchor.store(false, Ordering::Release);
            self.globals.locked.store(false, Ordering::Release);
        }
        Ok(())
    }

    fn set_keyboard_passthrough(&self, enabled: bool) -> Result<(), PlatformError> {
        if !self.globals.locked.load(Ordering::Acquire) {
            self.globals.kb_passthrough.store(enabled, Ordering::Release);
        } else if !enabled {
            self.globals.kb_passthrough.store(false, Ordering::Release);
        }
        Ok(())
    }

    fn release_and_warp(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        self.globals.awaiting_anchor.store(false, Ordering::Release);
        self.globals.kb_passthrough.store(false, Ordering::Release);
        self.globals.locked.store(false, Ordering::Release);
        let vw = self.globals.virt_w.load(Ordering::Relaxed);
        let vh = self.globals.virt_h.load(Ordering::Relaxed);
        let nx = (x_px.round() as i32).clamp(0, vw.saturating_sub(1).max(0));
        let ny = (y_px.round() as i32).clamp(0, vh.saturating_sub(1).max(0));
        self.globals.last_x.store(nx, Ordering::Relaxed);
        self.globals.last_y.store(ny, Ordering::Relaxed);
        self.globals.has_last.store(true, Ordering::Relaxed);
        let raw_x = self.globals.virt_x.load(Ordering::Relaxed) + nx;
        let raw_y = self.globals.virt_y.load(Ordering::Relaxed) + ny;
        // SAFETY: Warps cursor to the exact physical crossing entry point on local virtual desktop.
        unsafe {
            SetCursorPos(raw_x, raw_y);
        }
        Ok(())
    }

    fn hook_latency_snapshot(&self) -> HookLatencySnapshot {
        self.globals.dispatcher.tracker().snapshot()
    }

    fn capture_diagnostics(&self) -> CaptureDiagnostics {
        CaptureDiagnostics {
            backend: "win_ll_hook".to_owned(),
            hook_latency: self.globals.dispatcher.tracker().snapshot(),
            pointer_move_events: self.globals.pointer_move_events.load(Ordering::Relaxed),
            pointer_delta_events: self.globals.pointer_delta_events.load(Ordering::Relaxed),
            anchor_recenter_warps: 0,
            tap_disabled_by_timeout: 0,
            anchor_jumps_suppressed: self.globals.anchor_jumps_suppressed.load(Ordering::Relaxed),
            input_monitoring_fallback: false,
        }
    }

    fn update_display_bounds(&self, _display: DisplaySpec) {
        let (vx, vy, vw, vh, prim_w, prim_h) = query_virtual_desktop_metrics();
        self.globals.virt_x.store(vx, Ordering::Relaxed);
        self.globals.virt_y.store(vy, Ordering::Relaxed);
        self.globals.virt_w.store(vw as i32, Ordering::Relaxed);
        self.globals.virt_h.store(vh as i32, Ordering::Relaxed);
        self.globals
            .anchor_x
            .store((prim_w / 2) as i32, Ordering::Relaxed);
        self.globals
            .anchor_y
            .store((prim_h / 2) as i32, Ordering::Relaxed);
        let radius = ((prim_w.min(prim_h) as i32) / 6).clamp(96, 200);
        self.globals.settle_radius.store(radius, Ordering::Relaxed);
    }
}

#[derive(Debug)]
struct WinInputInjector {
    cursor: Mutex<WinAbsoluteCursor>,
    virt_x: AtomicI32,
    virt_y: AtomicI32,
    held_keys: Mutex<Vec<KeyCode>>,
    held_buttons: Mutex<Vec<MouseButton>>,
    move_delta_calls: AtomicU64,
    warp_calls: AtomicU64,
    inject_latency: HookLatencyTracker,
}

impl WinInputInjector {
    fn new(display: DisplaySpec, virt_x: i32, virt_y: i32) -> Self {
        Self {
            cursor: Mutex::new(WinAbsoluteCursor::new(
                display.pixel_width,
                display.pixel_height,
            )),
            virt_x: AtomicI32::new(virt_x),
            virt_y: AtomicI32::new(virt_y),
            held_keys: Mutex::new(Vec::with_capacity(16)),
            held_buttons: Mutex::new(Vec::with_capacity(8)),
            move_delta_calls: AtomicU64::new(0),
            warp_calls: AtomicU64::new(0),
            inject_latency: HookLatencyTracker::new(),
        }
    }

    fn send_absolute_cursor(norm_x: i32, norm_y: i32) {
        if !Self::send_via_elevated_if_active(&ElevatedCommand::WarpAbsolute { norm_x, norm_y }) {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: norm_x,
                        dy: norm_y,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            Self::send_inputs_local(&[input]);
        }
    }

    fn send_via_elevated_if_active(cmd: &ElevatedCommand) -> bool {
        let Some(client) = active_elevated_client() else {
            return false;
        };
        if client.send(cmd).is_ok() {
            return true;
        }
        // Detach off the input thread so worker cancellation/join never stalls incoming input.
        detach_elevated_client_async();
        false
    }

    fn send_inputs_local(inputs: &[INPUT]) -> bool {
        if inputs.is_empty() {
            return false;
        }
        // SAFETY: Valid contiguous slice of `INPUT` structs passed to Win32 `SendInput`.
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            )
        };
        if sent == 0 {
            UIPI_BLOCKED_COUNT.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Best-effort detection for silent Windows UIPI click drops where `SendInput` returns `1`
    /// even though the window under the cursor runs at a higher integrity level than this
    /// unelevated process.
    fn is_mouse_target_elevated_uipi() -> bool {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, HANDLE},
            Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
            System::Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
            UI::WindowsAndMessaging::{GetWindowThreadProcessId, WindowFromPoint},
        };

        const WIN32_ERROR_ACCESS_DENIED: i32 = 5;

        if is_process_elevated() {
            return false;
        }
        // SAFETY: Read-only Win32 queries against cursor point, HWND PID, and process token.
        unsafe {
            let mut pt = POINT { x: 0, y: 0 };
            let hwnd = if GetCursorPos(&raw mut pt) != 0 {
                let under = WindowFromPoint(pt);
                if under.is_null() {
                    GetForegroundWindow()
                } else {
                    under
                }
            } else {
                GetForegroundWindow()
            };
            if hwnd.is_null() {
                return false;
            }
            let mut pid = 0u32;
            let _ = GetWindowThreadProcessId(hwnd, &raw mut pid);
            if pid == 0 || pid == std::process::id() {
                return false;
            }
            let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc_handle.is_null() {
                return std::io::Error::last_os_error().raw_os_error()
                    == Some(WIN32_ERROR_ACCESS_DENIED);
            }
            let mut token: HANDLE = ptr::null_mut();
            let opened = OpenProcessToken(proc_handle, TOKEN_QUERY, &raw mut token);
            let elevated = if opened == 0 {
                std::io::Error::last_os_error().raw_os_error() == Some(WIN32_ERROR_ACCESS_DENIED)
            } else {
                let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
                let mut ret_len = 0u32;
                let ok = GetTokenInformation(
                    token,
                    TokenElevation,
                    (&raw mut elev).cast(),
                    size_of::<TOKEN_ELEVATION>() as u32,
                    &raw mut ret_len,
                );
                CloseHandle(token);
                ok != 0 && elev.TokenIsElevated != 0
            };
            CloseHandle(proc_handle);
            elevated
        }
    }

    fn button_to_code(button: MouseButton) -> u8 {
        match button {
            MouseButton::Left => 0,
            MouseButton::Right => 1,
            MouseButton::Middle => 2,
            MouseButton::Back => 3,
            MouseButton::Forward => 4,
        }
    }

    fn send_key_raw(code: KeyCode, state: KeyState) {
        let Some((vk, extended)) = keycode_to_win_vk(code) else {
            return;
        };
        let key_up = state == KeyState::Up;
        if Self::send_via_elevated_if_active(&ElevatedCommand::Key {
            vk,
            extended,
            key_up,
        }) {
            return;
        }
        let (scan, flags) = resolve_keybd_scan_and_flags(vk, extended, key_up);
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send_inputs_local(&[input]);
    }

    fn send_button_raw(button: MouseButton, state: ButtonState) {
        let button_up = state == ButtonState::Up;
        if Self::send_via_elevated_if_active(&ElevatedCommand::MouseButton {
            button_code: Self::button_to_code(button),
            button_up,
        }) {
            return;
        }
        let (flags, data) = match (button, state) {
            (MouseButton::Left, ButtonState::Down) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, ButtonState::Up) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, ButtonState::Down) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, ButtonState::Up) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, ButtonState::Down) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, ButtonState::Up) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::Back, ButtonState::Down) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON1)),
            (MouseButton::Back, ButtonState::Up) => (MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
            (MouseButton::Forward, ButtonState::Down) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON2)),
            (MouseButton::Forward, ButtonState::Up) => (MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
        };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        if Self::send_inputs_local(&[input])
            && state == ButtonState::Down
            && Self::is_mouse_target_elevated_uipi()
        {
            UIPI_BLOCKED_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl InputInjector for WinInputInjector {
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let start = Instant::now();
        let target = {
            let mut cursor = self
                .cursor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cursor.move_delta(dx, dy, || self.cursor_position())
        };
        if let Some((norm_x, norm_y)) = target {
            Self::send_absolute_cursor(norm_x, norm_y);
        }
        self.move_delta_calls.fetch_add(1, Ordering::Relaxed);
        self.inject_latency
            .record_ns(start.elapsed().as_nanos() as u64);
        Ok(())
    }

    fn warp_absolute(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        let start = Instant::now();
        let target = {
            let mut cursor = self
                .cursor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cursor.warp(x_px, y_px)
        };
        if let Some((norm_x, norm_y)) = target {
            Self::send_absolute_cursor(norm_x, norm_y);
        }
        self.warp_calls.fetch_add(1, Ordering::Relaxed);
        self.inject_latency
            .record_ns(start.elapsed().as_nanos() as u64);
        Ok(())
    }

    fn scroll(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let dy_wheel = if dy == 0.0 {
            0
        } else {
            (dy * WHEEL_DELTA as f32).round() as i32
        };
        let dx_wheel = if dx == 0.0 {
            0
        } else {
            (dx * WHEEL_DELTA as f32).round() as i32
        };
        if Self::send_via_elevated_if_active(&ElevatedCommand::Scroll { dx_wheel, dy_wheel }) {
            return Ok(());
        }
        if dy_wheel != 0 {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: dy_wheel as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            Self::send_inputs_local(&[input]);
        }
        if dx_wheel != 0 {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: dx_wheel as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            Self::send_inputs_local(&[input]);
        }
        Ok(())
    }

    fn key(&self, code: KeyCode, state: KeyState) -> Result<(), PlatformError> {
        if let Ok(mut guard) = self.held_keys.lock() {
            match state {
                KeyState::Down => {
                    if !guard.contains(&code) {
                        guard.push(code);
                    }
                }
                KeyState::Up => guard.retain(|k| *k != code),
            }
        }
        Self::send_key_raw(code, state);
        Ok(())
    }

    fn mouse_button(&self, button: MouseButton, state: ButtonState) -> Result<(), PlatformError> {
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
        Self::send_button_raw(button, state);
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), PlatformError> {
        let chunks = split_utf16_chunks(text, DEFAULT_TYPE_CHUNK_UTF16_UNITS);
        if chunks.is_empty() {
            return Ok(());
        }
        for chunk in chunks {
            if Self::send_via_elevated_if_active(&ElevatedCommand::TypeUnicode {
                utf16_units: chunk.clone(),
            }) {
                continue;
            }
            let mut inputs: Vec<INPUT> = Vec::with_capacity(chunk.len() * 2);
            for unit in chunk {
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: 0,
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: 0,
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            Self::send_inputs_local(&inputs);
        }
        Ok(())
    }

    fn release_all(&self) -> Result<(), PlatformError> {
        self.cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invalidate();
        let _ = Self::send_via_elevated_if_active(&ElevatedCommand::ReleaseAll);
        if let Ok(mut keys) = self.held_keys.lock() {
            for code in keys.drain(..) {
                Self::send_key_raw(code, KeyState::Up);
            }
        }
        if let Ok(mut buttons) = self.held_buttons.lock() {
            for button in buttons.drain(..) {
                Self::send_button_raw(button, ButtonState::Up);
            }
        }
        Ok(())
    }

    fn cursor_position(&self) -> (f32, f32) {
        let mut pt = POINT { x: 0, y: 0 };
        let vx = self.virt_x.load(Ordering::Relaxed);
        let vy = self.virt_y.load(Ordering::Relaxed);
        // SAFETY: Read-only Win32 cursor coordinate query.
        unsafe {
            if GetCursorPos(&raw mut pt) != 0 {
                return ((pt.x - vx) as f32, (pt.y - vy) as f32);
            }
        }
        (0.0, 0.0)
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

    fn send_sas(&self) -> Result<(), PlatformError> {
        let _ = self.release_all();
        if Self::send_via_elevated_if_active(&ElevatedCommand::SendSas) {
            return Ok(());
        }
        if crate::win_elevated::is_process_elevated()
            && crate::win_elevated::invoke_send_sas_local()
        {
            return Ok(());
        }
        Err(PlatformError::PermissionDenied(
            "Windows Ctrl+Alt+Del (SendSAS) requires the Unbezel elevated input helper or Administrator privileges"
                .to_owned(),
        ))
    }

    fn injector_diagnostics(&self) -> InjectorDiagnostics {
        let helper_connected = active_elevated_client().is_some();
        InjectorDiagnostics {
            backend: if helper_connected {
                "win_elevated_pipe".to_owned()
            } else if is_process_elevated() {
                "win_send_input_admin".to_owned()
            } else {
                "win_send_input".to_owned()
            },
            move_delta_calls: self.move_delta_calls.load(Ordering::Relaxed),
            warp_calls: self.warp_calls.load(Ordering::Relaxed),
            inject_latency: self.inject_latency.snapshot(),
            uipi_blocked_count: UIPI_BLOCKED_COUNT.load(Ordering::Relaxed),
            helper_failed_count: total_helper_failed_count(),
            elevated_helper_connected: helper_connected,
        }
    }

    fn update_display_bounds(&self, display: DisplaySpec) {
        let (vx, vy, ..) = query_virtual_desktop_metrics();
        self.virt_x.store(vx, Ordering::Relaxed);
        self.virt_y.store(vy, Ordering::Relaxed);
        self.cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update_bounds(display.pixel_width, display.pixel_height);
    }

    fn uipi_blocked_count(&self) -> u64 {
        UIPI_BLOCKED_COUNT.load(Ordering::Relaxed)
    }
}

/// Creates a standalone Windows clipboard backend without installing input hooks.
pub fn create_local_clipboard() -> Arc<dyn ClipboardBackend> {
    Arc::new(WinClipboardBackend::new())
}

#[derive(Debug, Default)]
#[allow(clippy::struct_field_names)]
struct WinClipboardCache {
    last_written_seq: Option<u64>,
    last_seen_seq: Option<u64>,
    last_meta: Option<LocalClipboardMeta>,
    cached_png: Option<(u64, Vec<u8>)>,
}

#[derive(Debug)]
struct WinClipboardBackend {
    png_format: u32,
    exclude_monitor_format: u32,
    allow_history_format: u32,
    allow_cloud_format: u32,
    state: Mutex<WinClipboardCache>,
    pending_remote_offer: Mutex<Option<PayloadOffer>>,
}

impl WinClipboardBackend {
    fn register_format(name: &str) -> u32 {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: Null-terminated UTF-16 clipboard format name passed to Win32 RegisterClipboardFormatW.
        unsafe { RegisterClipboardFormatW(wide.as_ptr()) }
    }

    fn new() -> Self {
        Self {
            png_format: Self::register_format("PNG"),
            exclude_monitor_format: Self::register_format(
                "ExcludeClipboardContentFromMonitorProcessing",
            ),
            allow_history_format: Self::register_format("CanIncludeInClipboardHistory"),
            allow_cloud_format: Self::register_format("CanUploadClipboardToCloud"),
            state: Mutex::new(WinClipboardCache::default()),
            pending_remote_offer: Mutex::new(None),
        }
    }

    fn write_clipboard_inner(
        &self,
        fmt: u32,
        raw_bytes: &[u8],
        sensitive: bool,
    ) -> Result<(), PlatformError> {
        let mut cache = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: Allocates moveable Win32 global memory, writes payload, transfers ownership to clipboard.
        unsafe {
            if OpenClipboard(ptr::null_mut()) == 0 {
                return Err(PlatformError::Clipboard("OpenClipboard failed".to_owned()));
            }
            EmptyClipboard();
            let set_ok = set_clipboard_global_bytes(fmt, raw_bytes);
            if set_ok && sensitive {
                for (marker_fmt, val) in [
                    (self.exclude_monitor_format, 1u32),
                    (self.allow_history_format, 0u32),
                    (self.allow_cloud_format, 0u32),
                ] {
                    if marker_fmt != 0 {
                        let _ = set_clipboard_global_bytes(marker_fmt, &val.to_ne_bytes());
                    }
                }
            }
            CloseClipboard();
            let new_seq = u64::from(GetClipboardSequenceNumber());
            cache.last_written_seq = Some(new_seq);
            cache.last_seen_seq = Some(new_seq);
            cache.last_meta = None;
            cache.cached_png = None;
            if !set_ok {
                return Err(PlatformError::Clipboard("SetClipboardData failed".to_owned()));
            }
        }
        Ok(())
    }
}

struct GlobalMemGuard(*mut c_void);

impl Drop for GlobalMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Handle was allocated by GlobalAlloc and ownership was not transferred to the OS.
            unsafe {
                let _ = GlobalFree(self.0);
            }
        }
    }
}

unsafe fn set_clipboard_global_bytes(fmt: u32, raw_bytes: &[u8]) -> bool {
    // SAFETY: Caller holds an open Win32 clipboard session; ownership transfers to OS only on success.
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, raw_bytes.len());
        if hmem.is_null() {
            return false;
        }
        let mut guard = GlobalMemGuard(hmem);
        let dst = GlobalLock(hmem).cast::<u8>();
        if dst.is_null() {
            return false;
        }
        ptr::copy_nonoverlapping(raw_bytes.as_ptr(), dst, raw_bytes.len());
        GlobalUnlock(hmem);
        if SetClipboardData(fmt, hmem).is_null() {
            return false;
        }
        // Ownership transferred to Windows clipboard.
        guard.0 = ptr::null_mut();
        true
    }
}

unsafe fn utf16_clipboard_utf8_len(h: *mut c_void) -> u64 {
    // SAFETY: Caller holds an open Win32 clipboard session containing `CF_UNICODETEXT`.
    unsafe {
        let byte_size = GlobalSize(h);
        if byte_size < 2 {
            return 0;
        }
        let ptr = GlobalLock(h).cast::<u16>();
        if ptr.is_null() {
            return 0;
        }
        let units = std::slice::from_raw_parts(ptr, byte_size / 2);
        let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        let mut utf8_len = 0u64;
        for decoded in std::char::decode_utf16(units[..end].iter().copied()) {
            let ch = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
            utf8_len += ch.len_utf8() as u64;
        }
        GlobalUnlock(h);
        utf8_len
    }
}

unsafe fn hdrop_paths(drop: HDROP) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    // SAFETY: the caller keeps the HDROP alive for the entire read.
    unsafe {
        if !drop.is_null() {
            let count = DragQueryFileW(drop, u32::MAX, ptr::null_mut(), 0);
            if count <= 2000 {
                for idx in 0..count {
                    let len = DragQueryFileW(drop, idx, ptr::null_mut(), 0);
                    if len == 0 || len > 32767 {
                        paths.clear();
                        break;
                    }
                    let mut buf = vec![0; len as usize + 1];
                    if DragQueryFileW(drop, idx, buf.as_mut_ptr(), len + 1) != len {
                        paths.clear();
                        break;
                    }
                    paths.push(PathBuf::from(OsString::from_wide(&buf[..len as usize])));
                }
            }
        }
    }
    paths
}

impl ClipboardBackend for WinClipboardBackend {
    fn file_clipboard_sequence(&self) -> Option<u64> {
        // SAFETY: no parameters or owned handles.
        Some(u64::from(unsafe { GetClipboardSequenceNumber() }))
    }

    fn read_local_files(&self) -> Result<Vec<PathBuf>, PlatformError> {
        let mut paths = Vec::new();
        // SAFETY: the clipboard owns the HDROP. Borrow only while open, never DragFinish it.
        unsafe {
            if IsClipboardFormatAvailable(CF_HDROP) == 0 {
                return Ok(paths);
            }
            if OpenClipboard(ptr::null_mut()) == 0 {
                return Err(PlatformError::Clipboard("clipboard busy".into()));
            }
            let drop = GetClipboardData(CF_HDROP) as HDROP;
            paths = hdrop_paths(drop);
            CloseClipboard();
        }
        Ok(paths)
    }

    fn install_file_clipboard(
        &self,
        entries: &[(PathBuf, bool)],
        prepare: crate::PrepareDroppedFile,
    ) -> Result<(), PlatformError> {
        drag::install_clipboard(entries, &prepare)
    }

    fn local_clipboard_sequence(&self) -> Option<u64> {
        let cache = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: Read-only Win32 sequence counter query.
        let seq = u64::from(unsafe { GetClipboardSequenceNumber() });
        (cache.last_written_seq != Some(seq)).then_some(seq)
    }

    fn read_local_meta(&self) -> Result<Option<LocalClipboardMeta>, PlatformError> {
        let mut cache = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: Read-only Win32 clipboard sequence & format availability inspection.
        unsafe {
            let seq = u64::from(GetClipboardSequenceNumber());
            if cache.last_written_seq == Some(seq) {
                cache.last_seen_seq = Some(seq);
                cache.last_meta = None;
                cache.cached_png = None;
                return Ok(None);
            }
            if cache.last_seen_seq == Some(seq) {
                return Ok(cache.last_meta.clone());
            }
            let has_files = IsClipboardFormatAvailable(CF_HDROP) != 0;
            let has_text = !has_files && IsClipboardFormatAvailable(CF_UNICODETEXT) != 0;
            let has_png = self.png_format != 0 && IsClipboardFormatAvailable(self.png_format) != 0;
            let has_dibv5 = IsClipboardFormatAvailable(CF_DIBV5) != 0;
            let has_dib = IsClipboardFormatAvailable(CF_DIB) != 0;
            let has_image = has_png || has_dibv5 || has_dib;
            if !has_text && !has_image {
                cache.last_seen_seq = Some(seq);
                cache.last_meta = None;
                cache.cached_png = None;
                return Ok(None);
            }
            if OpenClipboard(ptr::null_mut()) == 0 {
                // Distinguish temporary clipboard contention from an empty clipboard so the
                // runtime never advances its offline-replay baseline on a failed read.
                return Err(PlatformError::Clipboard(
                    "clipboard temporarily locked by another process".into(),
                ));
            }
            let mut mimes = Vec::new();
            let mut total_bytes = 0u64;
            let raw_png = if has_png {
                read_global_clipboard_raw(self.png_format).ok()
            } else {
                None
            };
            let raw_dibv5 = if raw_png
                .as_deref()
                .is_none_or(|b| !crate::dib::is_valid_png(b))
                && has_dibv5
            {
                read_global_clipboard_raw(CF_DIBV5).ok()
            } else {
                None
            };
            let raw_dib = if raw_png
                .as_deref()
                .is_none_or(|b| !crate::dib::is_valid_png(b))
                && has_dib
            {
                read_global_clipboard_raw(CF_DIB).ok()
            } else {
                None
            };
            let encoded_png = crate::dib::select_best_win_image_png(
                raw_png.as_deref(),
                raw_dibv5.as_deref(),
                raw_dib.as_deref(),
            );
            if let Some(ref png_bytes) = encoded_png {
                total_bytes = total_bytes.max(png_bytes.len() as u64);
                mimes.push("image/png".to_owned());
            }
            if has_text {
                let h = GetClipboardData(CF_UNICODETEXT);
                if !h.is_null() {
                    let utf8_bytes = utf16_clipboard_utf8_len(h);
                    if utf8_bytes > 0 {
                        total_bytes = total_bytes.max(utf8_bytes);
                        mimes.push("text/plain".to_owned());
                    }
                }
            }
            CloseClipboard();
            let meta = if mimes.is_empty() {
                None
            } else {
                Some(LocalClipboardMeta {
                    sequence: seq,
                    mime_types: mimes,
                    total_bytes,
                })
            };
            cache.last_seen_seq = Some(seq);
            cache.last_meta.clone_from(&meta);
            cache.cached_png = encoded_png.map(|bytes| (seq, bytes));
            Ok(meta)
        }
    }

    fn read_local_bytes(&self, mime_type: &str) -> Result<Vec<u8>, PlatformError> {
        let mut cache = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: Opens Win32 clipboard, locks global handle, copies out owned bytes, and closes.
        unsafe {
            let seq = u64::from(GetClipboardSequenceNumber());
            if mime_type == "image/png"
                && let Some((cached_seq, ref bytes)) = cache.cached_png
                && cached_seq == seq
            {
                return Ok(bytes.clone());
            }
            if OpenClipboard(ptr::null_mut()) == 0 {
                return Err(PlatformError::Clipboard("OpenClipboard failed".to_owned()));
            }
            let res = if mime_type == "image/png" {
                let raw_png =
                    if self.png_format != 0 && IsClipboardFormatAvailable(self.png_format) != 0 {
                        read_global_clipboard_raw(self.png_format).ok()
                    } else {
                        None
                    };
                let valid_png = raw_png.as_deref().is_some_and(crate::dib::is_valid_png);
                let raw_dibv5 = if !valid_png && IsClipboardFormatAvailable(CF_DIBV5) != 0 {
                    read_global_clipboard_raw(CF_DIBV5).ok()
                } else {
                    None
                };
                let raw_dib = if !valid_png && IsClipboardFormatAvailable(CF_DIB) != 0 {
                    read_global_clipboard_raw(CF_DIB).ok()
                } else {
                    None
                };
                crate::dib::select_best_win_image_png(
                    raw_png.as_deref(),
                    raw_dibv5.as_deref(),
                    raw_dib.as_deref(),
                )
                .ok_or_else(|| {
                    PlatformError::Clipboard(
                        "Windows clipboard does not contain valid PNG or decodable DIB image"
                            .to_owned(),
                    )
                })
            } else if mime_type == "text/plain" {
                read_global_clipboard_utf16_as_utf8()
            } else {
                Err(PlatformError::Clipboard(format!(
                    "unsupported Windows clipboard mime `{mime_type}`"
                )))
            };
            CloseClipboard();
            if mime_type == "image/png"
                && let Ok(ref png_bytes) = res
            {
                cache.cached_png = Some((seq, png_bytes.clone()));
            }
            res
        }
    }

    fn advertise_remote_lazy(&self, offer: &PayloadOffer) -> Result<(), PlatformError> {
        if let Ok(mut guard) = self.pending_remote_offer.lock() {
            *guard = Some(offer.clone());
        }
        Ok(())
    }

    fn write_local_bytes(&self, mime_type: &str, bytes: &[u8]) -> Result<(), PlatformError> {
        let (fmt, raw_bytes): (u32, Vec<u8>) = if mime_type == "image/png" && self.png_format != 0 {
            (self.png_format, bytes.to_vec())
        } else if mime_type == "text/plain" {
            let text = String::from_utf8_lossy(bytes);
            let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let mut out = Vec::with_capacity(utf16.len() * 2);
            for unit in utf16 {
                out.extend_from_slice(&unit.to_ne_bytes());
            }
            (CF_UNICODETEXT, out)
        } else {
            return Err(PlatformError::Clipboard(format!(
                "unsupported Windows clipboard write mime `{mime_type}`"
            )));
        };

        self.write_clipboard_inner(fmt, &raw_bytes, false)
    }

    fn write_local_text(&self, text: &str, sensitive: bool) -> Result<(), PlatformError> {
        let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let mut out = Vec::with_capacity(utf16.len() * 2);
        for unit in utf16 {
            out.extend_from_slice(&unit.to_ne_bytes());
        }
        self.write_clipboard_inner(CF_UNICODETEXT, &out, sensitive)
    }
}

unsafe fn read_global_clipboard_raw(fmt: u32) -> Result<Vec<u8>, PlatformError> {
    // SAFETY: Caller holds an open Win32 clipboard session.
    unsafe {
        let h = GetClipboardData(fmt);
        if h.is_null() {
            return Err(PlatformError::Clipboard("clipboard format absent".to_owned()));
        }
        let size = GlobalSize(h);
        let ptr = GlobalLock(h).cast::<u8>();
        if ptr.is_null() {
            return Err(PlatformError::Clipboard("GlobalLock returned null".to_owned()));
        }
        let slice = std::slice::from_raw_parts(ptr, size);
        let out = slice.to_vec();
        GlobalUnlock(h);
        Ok(out)
    }
}

unsafe fn read_global_clipboard_utf16_as_utf8() -> Result<Vec<u8>, PlatformError> {
    // SAFETY: Caller holds an open Win32 clipboard session containing `CF_UNICODETEXT`.
    unsafe {
        let h = GetClipboardData(CF_UNICODETEXT);
        if h.is_null() {
            return Err(PlatformError::Clipboard("CF_UNICODETEXT absent".to_owned()));
        }
        let byte_size = GlobalSize(h);
        let ptr = GlobalLock(h).cast::<u16>();
        if ptr.is_null() {
            return Err(PlatformError::Clipboard("GlobalLock returned null".to_owned()));
        }
        let units = std::slice::from_raw_parts(ptr, byte_size / 2);
        let nul_pos = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        let text = String::from_utf16_lossy(&units[..nul_pos]);
        GlobalUnlock(h);
        Ok(text.into_bytes())
    }
}

#[derive(Debug)]
struct WinEdgeCatcher {
    globals: Arc<HookRuntimeGlobals>,
    hwnd_raw: isize,
    virt_x: i32,
    virt_y: i32,
    screen_w: i32,
    screen_h: i32,
}

impl EdgeCatcher for WinEdgeCatcher {
    fn set_active_edge(
        &self,
        edge: Option<Edge>,
        _shelf_item_count: usize,
    ) -> Result<(), PlatformError> {
        let hwnd = self.hwnd_raw as HWND;
        if hwnd.is_null() {
            return Ok(());
        }
        let code = match edge {
            None => 0,
            Some(Edge::Left) => 1,
            Some(Edge::Right) => 2,
            Some(Edge::Top) => 3,
            Some(Edge::Bottom) => 4,
        };
        self.globals.active_edge.store(code, Ordering::Relaxed);

        // SAFETY: Repositions the private topmost edge strip and toggles `WS_EX_TRANSPARENT`.
        unsafe {
            match edge {
                None => {
                    let style = GetWindowLongW(hwnd, GWL_EXSTYLE) | (WS_EX_TRANSPARENT as i32);
                    SetWindowLongW(hwnd, GWL_EXSTYLE, style);
                    ShowWindow(hwnd, SW_HIDE);
                }
                Some(active) => {
                    let (pos_x, pos_y, width, height) = match active {
                        Edge::Left => (self.virt_x, self.virt_y, EDGE_STRIP_PX, self.screen_h),
                        Edge::Right => (
                            self.virt_x + self.screen_w - EDGE_STRIP_PX,
                            self.virt_y,
                            EDGE_STRIP_PX,
                            self.screen_h,
                        ),
                        Edge::Top => (self.virt_x, self.virt_y, self.screen_w, EDGE_STRIP_PX),
                        Edge::Bottom => (
                            self.virt_x,
                            self.virt_y + self.screen_h - EDGE_STRIP_PX,
                            self.screen_w,
                            EDGE_STRIP_PX,
                        ),
                    };
                    let style = GetWindowLongW(hwnd, GWL_EXSTYLE) & !(WS_EX_TRANSPARENT as i32);
                    SetWindowLongW(hwnd, GWL_EXSTYLE, style);
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        pos_x,
                        pos_y,
                        width,
                        height,
                        SWP_NOACTIVATE,
                    );
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
        }
        Ok(())
    }
}

/// Creates a standalone Windows screen capture backend without starting input hooks.
/// Returns `true` when the active interactive Windows desktop (such as `WinSta0\Winlogon` Lock
/// Screen, Login Screen, or UAC Secure Desktop) is inaccessible to the current GUI process.
pub fn is_active_input_desktop_inaccessible() -> bool {
    elevated_desktop_inaccessible()
}

/// Persistent session to the `LocalSystem` Session-N Secure Desktop screen capture pipe.
#[derive(Debug)]
pub struct ElevatedCaptureSession {
    client: ElevatedCaptureClient,
}

impl ElevatedCaptureSession {
    /// Connects to the `UnbezelInputService` Session-N Secure Desktop capture pipe, starting the
    /// installed Windows service briefly if needed.
    pub fn connect(wait_timeout: Duration) -> Result<Self, PlatformError> {
        let (svc_installed, mut svc_running) = query_windows_service_status();
        CACHED_SERVICE_INSTALLED.store(if svc_installed { 2 } else { 1 }, Ordering::Relaxed);
        if !svc_installed {
            return Err(PlatformError::PermissionDenied(
                "远端 Windows 正处于锁屏/登录安全桌面，需在远端「系统权限」安装 Unbezel 系统服务后才能查看画面并输入密码"
                    .to_owned(),
            ));
        }
        if !svc_running {
            svc_running = start_windows_service_and_wait(Duration::from_secs(2));
        }
        CACHED_SERVICE_RUNNING.store(if svc_running { 2 } else { 1 }, Ordering::Relaxed);
        match ElevatedCaptureClient::connect_service(wait_timeout) {
            Ok(client) => {
                HELPER_OUTDATED.store(false, Ordering::Release);
                Ok(Self { client })
            }
            Err(ConnectElevatedError::Outdated(msg)) => {
                HELPER_OUTDATED.store(true, Ordering::Release);
                Err(PlatformError::PermissionDenied(msg))
            }
            Err(ConnectElevatedError::Other(msg)) => Err(PlatformError::Os(msg)),
        }
    }

    /// Captures canonical display `display_index` from the active desktop (`Winlogon` or `Default`)
    /// as tightly-packed opaque BGRA8 pixels.
    pub fn capture_display_bgra(
        &mut self,
        display_index: u32,
        max_width: u32,
    ) -> Result<ElevatedCapturedFrame, PlatformError> {
        self.client
            .capture_display(display_index, max_width)
            .map_err(PlatformError::Os)
    }
}

pub fn create_local_screen_capture() -> Arc<dyn ScreenCapture> {
    Arc::new(WinScreenCapture)
}

#[derive(Debug)]
struct WinScreenCapture;

impl ScreenCapture for WinScreenCapture {
    fn capture_screen(
        &self,
        req: &ScreenCaptureRequest,
    ) -> Result<CapturedScreen, PlatformError> {
        let (virt_x, virt_y, virt_w, virt_h, _, _) = query_virtual_desktop_metrics();
        let (src_x, src_y, src_w, src_h) = if let Some(region) = req.region {
            let x = region.x.min(virt_w.saturating_sub(1));
            let y = region.y.min(virt_h.saturating_sub(1));
            let w = region.width.max(1).min(virt_w.saturating_sub(x).max(1));
            let h = region.height.max(1).min(virt_h.saturating_sub(y).max(1));
            (virt_x + x as i32, virt_y + y as i32, w, h)
        } else {
            (virt_x, virt_y, virt_w.max(1), virt_h.max(1))
        };

        let (out_w, out_h) = if let Some(max_w) = req.max_width
            && max_w > 0
            && src_w > max_w
        {
            let target_h =
                ((u64::from(src_h) * u64::from(max_w)) / u64::from(src_w.max(1))).max(1) as u32;
            (max_w, target_h)
        } else {
            (src_w, src_h)
        };
        let local_res = if is_active_input_desktop_inaccessible() {
            Err(PlatformError::PermissionDenied(
                "active Windows desktop is Winlogon/Secure Desktop".to_owned(),
            ))
        } else {
            capture_gdi_rgba(GdiBlitRect {
                src_x,
                src_y,
                src_w,
                src_h,
                dst_w: out_w,
                dst_h: out_h,
            })
        };
        let (final_w, final_h, rgba) = match local_res {
            Ok(rgba) => (out_w, out_h, rgba),
            Err(local_err) => {
                let mut elevated = ElevatedCaptureSession::connect(Duration::from_millis(250))
                    .map_err(|_| local_err)?;
                let mut frame = elevated.capture_display_bgra(0, req.max_width.unwrap_or(0))?;
                for px in frame.bgra.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                    px[3] = 255;
                }
                (frame.width, frame.height, frame.bgra)
            }
        };
        let bytes = encode_rgba_png(final_w, final_h, &rgba)?;
        let scale_factor = (final_w as f32) / (src_w.max(1) as f32);

        Ok(CapturedScreen {
            request_id: req.request_id,
            width: final_w,
            height: final_h,
            logical_width: src_w,
            logical_height: src_h,
            scale_factor,
            mime_type: "image/png".to_owned(),
            bytes,
        })
    }
}

#[derive(Clone, Copy)]
struct GdiBlitRect {
    src_x: i32,
    src_y: i32,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
}

unsafe fn blit_screen_to_dc(mem_dc: HDC, screen_dc: HDC, rect: GdiBlitRect) -> i32 {
    // SAFETY: Caller provides valid compatible memory DC and screen DC with a selected bitmap
    // matching `(rect.dst_w, rect.dst_h)`.
    unsafe {
        if rect.dst_w == rect.src_w && rect.dst_h == rect.src_h {
            BitBlt(
                mem_dc,
                0,
                0,
                rect.dst_w as i32,
                rect.dst_h as i32,
                screen_dc,
                rect.src_x,
                rect.src_y,
                SRCCOPY,
            )
        } else {
            let _ = SetStretchBltMode(mem_dc, HALFTONE);
            let _ = SetBrushOrgEx(mem_dc, 0, 0, ptr::null_mut());
            StretchBlt(
                mem_dc,
                0,
                0,
                rect.dst_w as i32,
                rect.dst_h as i32,
                screen_dc,
                rect.src_x,
                rect.src_y,
                rect.src_w as i32,
                rect.src_h as i32,
                SRCCOPY,
            )
        }
    }
}

fn capture_gdi_rgba(rect: GdiBlitRect) -> Result<Vec<u8>, PlatformError> {
    // SAFETY: Standard Win32 GDI BitBlt/StretchBlt(HALFTONE) + GetDIBits screen copy with
    // deterministic cleanup of all DC/bitmap handles.
    unsafe {
        let screen_dc = GetDC(ptr::null_mut());
        if screen_dc.is_null() {
            return Err(PlatformError::Os("GetDC(NULL) failed".to_owned()));
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_null() {
            ReleaseDC(ptr::null_mut(), screen_dc);
            return Err(PlatformError::Os("CreateCompatibleDC failed".to_owned()));
        }
        let bmp = CreateCompatibleBitmap(screen_dc, rect.dst_w as i32, rect.dst_h as i32);
        if bmp.is_null() {
            DeleteDC(mem_dc);
            ReleaseDC(ptr::null_mut(), screen_dc);
            return Err(PlatformError::Os("CreateCompatibleBitmap failed".to_owned()));
        }
        let old_obj = SelectObject(mem_dc, bmp);
        let blt_ok = blit_screen_to_dc(mem_dc, screen_dc, rect);

        let mut buf = vec![0u8; (rect.dst_w as usize) * (rect.dst_h as usize) * 4];
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: rect.dst_w as i32,
            biHeight: -(rect.dst_h as i32), // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };

        let lines = if blt_ok != 0 {
            GetDIBits(
                mem_dc,
                bmp,
                0,
                rect.dst_h,
                buf.as_mut_ptr().cast(),
                &raw mut bmi,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };

        SelectObject(mem_dc, old_obj);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
        ReleaseDC(ptr::null_mut(), screen_dc);

        if blt_ok == 0 || lines == 0 {
            return Err(PlatformError::Os(
                "Win32 GDI BitBlt/StretchBlt/GetDIBits screen capture failed".to_owned(),
            ));
        }

        // Convert BGRA (Windows DIB) -> RGBA (PNG).
        for px in buf.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
            px[3] = 255;
        }
        Ok(buf)
    }
}

/// Plays a subtle asynchronous Windows notification chime (`MB_ICONASTERISK`) for incoming SMS OTPs.
pub fn play_otp_chime() {
    use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
    use windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONASTERISK;
    // SAFETY: `MessageBeep` is a thread-safe asynchronous Win32 audio cue.
    unsafe {
        let _ = MessageBeep(MB_ICONASTERISK);
    }
}
