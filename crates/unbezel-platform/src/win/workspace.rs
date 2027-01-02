//! Windows native workspace primitives: display wake (`SetThreadExecutionState`), screen lock
//! (`LockWorkStation`), global shortcuts (`RegisterHotKey` on a dedicated pump thread), privacy
//! curtain (`SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` + physical `Esc×3` hook), and
//! adaptive display profile negotiation (`EnumDisplaySettingsExW` / `ChangeDisplaySettingsExW`).

#![allow(unsafe_code, clippy::cast_possible_wrap)]

use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use windows_sys::{
    Win32::{
        Foundation::{
            CloseHandle, GetLastError, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT,
            RECT, WPARAM,
        },
        Graphics::Gdi::{
            BeginPaint, CDS_TEST, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, ChangeDisplaySettingsExW,
            CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DEVMODEW,
            DISP_CHANGE_SUCCESSFUL, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP,
            DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, DM_BITSPERPEL, DM_DISPLAYFREQUENCY,
            DM_PELSHEIGHT, DM_PELSWIDTH, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject,
            DrawTextW, ENUM_CURRENT_SETTINGS, EndPaint, EnumDisplayDevicesW, EnumDisplayMonitors,
            EnumDisplaySettingsExW, FF_SWISS, FW_MEDIUM, FillRect, GetMonitorInfoW, HDC, HMONITOR,
            InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
            MONITORINFOEXW, MonitorFromPoint, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject,
            SetBkMode, SetTextColor, TRANSPARENT, UpdateWindow,
        },
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            Power::{
                ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, GetSystemPowerStatus, HPOWERNOTIFY,
                POWERBROADCAST_SETTING, PowerClearRequest, PowerCreateRequest,
                PowerRequestDisplayRequired, PowerRequestSystemRequired, PowerSetRequest,
                RegisterPowerSettingNotification, SYSTEM_POWER_STATUS, SetThreadExecutionState,
                UnregisterPowerSettingNotification,
            },
            SystemInformation::OSVERSIONINFOW,
            Threading::{
                GetCurrentThreadId, POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT,
                REASON_CONTEXT_0,
            },
        },
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_MOUSE, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
                MOD_WIN, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK,
                MOUSEINPUT, RegisterHotKey, SendInput, UnregisterHotKey, VK_ESCAPE,
            },
            WindowsAndMessaging::{
                CallNextHookEx, CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW,
                DestroyWindow, DispatchMessageW, GetClientRect, GetClipCursor, GetCursorPos,
                GetMessageW, GetSystemMetrics, GetWindowRect, HHOOK, HWND_MESSAGE, HWND_TOPMOST,
                KBDLLHOOKSTRUCT, LLKHF_INJECTED, LWA_ALPHA, MSG, PBT_APMRESUMESUSPEND,
                PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE, PostMessageW, PostQuitMessage,
                PostThreadMessageW, RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
                SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
                SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos,
                SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx,
                WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL, WM_APP, WM_CLOSE, WM_DESTROY,
                WM_DISPLAYCHANGE, WM_HOTKEY, WM_KEYDOWN, WM_PAINT, WM_POWERBROADCAST, WM_QUIT,
                WM_SYSKEYDOWN, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
                WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_OVERLAPPED, WS_POPUP,
            },
        },
    },
    core::GUID,
};

use crate::{
    display_profile::{DisplayModeInfo, MIN_SAFE_DISPLAY_HEIGHT, MIN_SAFE_DISPLAY_WIDTH},
    keymap_win::keycode_to_win_vk,
    privacy::{
        PrivacyEscapeCallback, TripleEscTracker, WIN10_2004_MIN_BUILD,
        windows_supports_exclude_from_capture,
    },
    shortcut::{
        GlobalShortcut, GlobalShortcutCallback, GlobalShortcutEvent, GlobalShortcutId,
        ShortcutModifiers, current_timestamp_ms,
    },
};

const WM_UNBEZEL_HOTKEY_CMD: u32 = WM_APP + 0x41;
const POWER_REQUEST_CONTEXT_VERSION_0: u32 = 0;

// Win32 power-setting GUIDs for display power transitions (`WM_POWERBROADCAST`).
static GUID_CONSOLE_DISPLAY_STATE: GUID = GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47);
static GUID_MONITOR_POWER_ON: GUID = GUID::from_u128(0x02731015_4510_4526_99e6_e5a17ebd1aea);

#[link(name = "user32")]
unsafe extern "system" {
    fn LockWorkStation() -> i32;
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

// ============================================================================
// 1. Display Power Monitor, Power Request Guards & Remote Display Wake
// ============================================================================

static WIN_DISPLAY_ASLEEP: AtomicBool = AtomicBool::new(false);
static WIN_POWER_NOTIFY_REGISTERED: AtomicBool = AtomicBool::new(false);
const WIN_POWER_MONITOR_RETRY_COOLDOWN: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
enum PowerMonitorState {
    Stopped { last_attempt: Option<Instant> },
    Starting,
    Running,
}

static WIN_POWER_MONITOR_STATE: OnceLock<Mutex<PowerMonitorState>> = OnceLock::new();

fn power_monitor_state() -> &'static Mutex<PowerMonitorState> {
    WIN_POWER_MONITOR_STATE
        .get_or_init(|| Mutex::new(PowerMonitorState::Stopped { last_attempt: None }))
}

fn set_power_monitor_state(next: PowerMonitorState) {
    let mut guard = power_monitor_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = next;
}

unsafe extern "system" fn win_power_monitor_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_DESTROY {
        WIN_POWER_NOTIFY_REGISTERED.store(false, Ordering::Release);
        WIN_DISPLAY_ASLEEP.store(false, Ordering::Release);
        // SAFETY: Terminate the dedicated power-monitor message loop cleanly so cleanup runs and
        // `PowerMonitorState` transitions back to `Stopped` for bounded retry.
        unsafe {
            PostQuitMessage(0);
        }
        return 0;
    }
    if msg == WM_POWERBROADCAST {
        if wparam == PBT_POWERSETTINGCHANGE as usize && lparam != 0 {
            // SAFETY: Windows delivers a valid `POWERBROADCAST_SETTING` pointer in `lparam` for
            // `PBT_POWERSETTINGCHANGE`; we validate `DataLength >= 4` before reading the `u32`.
            let setting = unsafe { &*(lparam as *const POWERBROADCAST_SETTING) };
            if setting.DataLength >= std::mem::size_of::<u32>() as u32 {
                let value =
                    unsafe { ptr::read_unaligned(ptr::addr_of!(setting.Data).cast::<u32>()) };
                if guid_eq(&setting.PowerSetting, &GUID_CONSOLE_DISPLAY_STATE) {
                    WIN_DISPLAY_ASLEEP.store(
                        crate::privacy::windows_console_display_state_is_asleep(value),
                        Ordering::Release,
                    );
                } else if guid_eq(&setting.PowerSetting, &GUID_MONITOR_POWER_ON) {
                    WIN_DISPLAY_ASLEEP.store(
                        crate::privacy::windows_monitor_power_on_is_asleep(value),
                        Ordering::Release,
                    );
                }
            }
            return 1;
        }
        if wparam == PBT_APMSUSPEND as usize {
            if WIN_POWER_NOTIFY_REGISTERED.load(Ordering::Acquire) {
                WIN_DISPLAY_ASLEEP.store(true, Ordering::Release);
            }
            return 1;
        }
        if wparam == PBT_APMRESUMESUSPEND as usize {
            // Interactive user resume clears any stale suspend latch if the display-state
            // notification was missed; a subsequent `PBT_POWERSETTINGCHANGE` immediately updates
            // the exact display state.
            WIN_DISPLAY_ASLEEP.store(false, Ordering::Release);
            return 1;
        }
    }
    // SAFETY: Standard Win32 default window procedure forwarding.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn run_win_power_monitor_loop(ready_tx: &mpsc::SyncSender<Result<(), String>>) {
    let class_name = to_wide_nul("UnbezelPowerMonitorWindow");
    let window_title = to_wide_nul("Unbezel Power Monitor");
    // SAFETY: Dedicated GUI thread owns the hidden top-level window and its power notifications.
    // A hidden top-level `WS_OVERLAPPED` window (never shown, not `HWND_MESSAGE`) guarantees
    // `WM_POWERBROADCAST` delivery on all Windows 10/11 builds (S3 and Modern Standby).
    unsafe {
        let hinstance = GetModuleHandleW(ptr::null());
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(win_power_monitor_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        let _ = RegisterClassW(&raw const wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class_name.as_ptr(),
            window_title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            ptr::null_mut(),
        );
        if hwnd.is_null() {
            let err = format!(
                "CreateWindowExW failed for power monitor (win32 error {})",
                GetLastError()
            );
            set_power_monitor_state(PowerMonitorState::Stopped {
                last_attempt: Some(Instant::now()),
            });
            let _ = ready_tx.send(Err(err));
            return;
        }
        let mut notify: HPOWERNOTIFY = RegisterPowerSettingNotification(
            hwnd as HANDLE,
            &raw const GUID_CONSOLE_DISPLAY_STATE,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        );
        if notify == 0 {
            notify = RegisterPowerSettingNotification(
                hwnd as HANDLE,
                &raw const GUID_MONITOR_POWER_ON,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            );
        }
        if notify == 0 {
            let err = format!(
                "RegisterPowerSettingNotification failed for both display GUIDs (win32 error {})",
                GetLastError()
            );
            let _ = DestroyWindow(hwnd);
            WIN_POWER_NOTIFY_REGISTERED.store(false, Ordering::Release);
            WIN_DISPLAY_ASLEEP.store(false, Ordering::Release);
            set_power_monitor_state(PowerMonitorState::Stopped {
                last_attempt: Some(Instant::now()),
            });
            let _ = ready_tx.send(Err(err));
            return;
        }
        WIN_POWER_NOTIFY_REGISTERED.store(true, Ordering::Release);
        set_power_monitor_state(PowerMonitorState::Running);
        let _ = ready_tx.send(Ok(()));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, ptr::null_mut(), 0, 0) > 0 {
            let _ = TranslateMessage(&raw const msg);
            let _ = DispatchMessageW(&raw const msg);
        }
        WIN_POWER_NOTIFY_REGISTERED.store(false, Ordering::Release);
        WIN_DISPLAY_ASLEEP.store(false, Ordering::Release);
        let _ = UnregisterPowerSettingNotification(notify);
        let _ = DestroyWindow(hwnd);
        set_power_monitor_state(PowerMonitorState::Stopped {
            last_attempt: Some(Instant::now()),
        });
    }
}

fn ensure_win_power_monitor_started() {
    {
        let mut guard = power_monitor_state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (running_or_starting, elapsed) = match *guard {
            PowerMonitorState::Running | PowerMonitorState::Starting => (true, None),
            PowerMonitorState::Stopped { last_attempt } => {
                (false, last_attempt.map(|t| t.elapsed()))
            }
        };
        if !crate::privacy::windows_power_monitor_should_retry(
            running_or_starting,
            elapsed,
            WIN_POWER_MONITOR_RETRY_COOLDOWN,
        ) {
            return;
        }
        *guard = PowerMonitorState::Starting;
    }

    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    match thread::Builder::new()
        .name("unbezel-win-power-monitor".to_owned())
        .spawn(move || run_win_power_monitor_loop(&ready_tx))
    {
        Ok(_) => match ready_rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Ok(())) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(Err(err)) => {
                eprintln!("[unbezel-platform] windows power monitor init failed: {err}");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                eprintln!("[unbezel-platform] windows power monitor exited during startup");
                set_power_monitor_state(PowerMonitorState::Stopped {
                    last_attempt: Some(Instant::now()),
                });
            }
        },
        Err(err) => {
            eprintln!("[unbezel-platform] failed to spawn windows power monitor thread: {err}");
            set_power_monitor_state(PowerMonitorState::Stopped {
                last_attempt: Some(Instant::now()),
            });
        }
    }
}

/// Process-wide, thread-independent Win32 Power Request RAII guard (`PowerCreateRequest` /
/// `PowerSetRequest` / `PowerClearRequest`). Safe to move across threads and hold concurrently.
#[derive(Debug)]
pub(crate) struct WinPowerAssertion {
    handle: usize,
    display_required: bool,
}

impl WinPowerAssertion {
    fn create(reason: &str, display_required: bool) -> Result<Self, String> {
        let mut reason_wide = to_wide_nul(reason);
        let ctx = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION_0,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: reason_wide.as_mut_ptr(),
            },
        };
        // SAFETY: `reason_wide` stays alive for the duration of `PowerCreateRequest`; kernel
        // copies the reason string synchronously. Any failure clears/closes the handle cleanly.
        unsafe {
            let handle = PowerCreateRequest(&raw const ctx);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return Err(format!(
                    "PowerCreateRequest failed (win32 error {})",
                    GetLastError()
                ));
            }
            if PowerSetRequest(handle, PowerRequestSystemRequired) == 0 {
                let err = GetLastError();
                let _ = CloseHandle(handle);
                return Err(format!(
                    "PowerSetRequest(SystemRequired) failed (win32 error {err})"
                ));
            }
            if display_required && PowerSetRequest(handle, PowerRequestDisplayRequired) == 0 {
                let err = GetLastError();
                let _ = PowerClearRequest(handle, PowerRequestSystemRequired);
                let _ = CloseHandle(handle);
                return Err(format!(
                    "PowerSetRequest(DisplayRequired) failed (win32 error {err})"
                ));
            }
            Ok(Self {
                handle: handle as usize,
                display_required,
            })
        }
    }

    pub(crate) fn prevent_system_sleep(reason: &str) -> Result<Self, String> {
        Self::create(reason, false)
    }

    pub(crate) fn prevent_display_sleep(reason: &str) -> Result<Self, String> {
        Self::create(reason, true)
    }
}

impl Drop for WinPowerAssertion {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: Valid kernel handle owned exclusively by this guard; never panics or locks.
            unsafe {
                let handle = self.handle as HANDLE;
                if self.display_required {
                    let _ = PowerClearRequest(handle, PowerRequestDisplayRequired);
                }
                let _ = PowerClearRequest(handle, PowerRequestSystemRequired);
                let _ = CloseHandle(handle);
            }
            self.handle = 0;
        }
    }
}

fn make_abs_mouse_input(norm_x: i32, norm_y: i32) -> INPUT {
    INPUT {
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
    }
}

fn rect_to_pixel_rect(r: RECT) -> crate::privacy::PixelRect {
    crate::privacy::PixelRect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

/// Attempts a single atomic zero-net-displacement absolute `SendInput` round-trip strictly within
/// the cursor's active monitor and `GetClipCursor` bounds. Shared between the local process and
/// the authorized elevated helper's active-desktop input thread.
pub(crate) fn try_local_atomic_wake_nudge() -> Result<(), String> {
    // SAFETY: Standard Win32 read-only cursor/monitor/clip queries and atomic `SendInput`.
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        if GetCursorPos(&raw mut pt) == 0 {
            return Err(format!(
                "GetCursorPos failed (win32 error {})",
                GetLastError()
            ));
        }
        let vleft = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vtop = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vwidth = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vheight = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if vwidth <= 0 || vheight <= 0 {
            return Err(format!(
                "invalid virtual desktop metrics ({vwidth}x{vheight})"
            ));
        }
        let vdesk = crate::privacy::PixelRect {
            left: vleft,
            top: vtop,
            right: vleft.saturating_add(vwidth),
            bottom: vtop.saturating_add(vheight),
        };
        let mut monitor_rect = vdesk;
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if !hmon.is_null() {
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &raw mut mi) != 0 {
                monitor_rect = rect_to_pixel_rect(mi.rcMonitor);
            }
        }
        let mut clip_raw: RECT = std::mem::zeroed();
        let clip_rect =
            (GetClipCursor(&raw mut clip_raw) != 0).then(|| rect_to_pixel_rect(clip_raw));

        let orig_norm_x =
            crate::win_elevated::pixel_to_win_abs_norm(f64::from(pt.x - vleft), vwidth as u32);
        let orig_norm_y =
            crate::win_elevated::pixel_to_win_abs_norm(f64::from(pt.y - vtop), vheight as u32);

        if let Some((nx, ny)) =
            crate::privacy::windows_wake_nudge_target(pt.x, pt.y, monitor_rect, clip_rect, vdesk)
        {
            let nudge_norm_x =
                crate::win_elevated::pixel_to_win_abs_norm(f64::from(nx - vleft), vwidth as u32);
            let nudge_norm_y =
                crate::win_elevated::pixel_to_win_abs_norm(f64::from(ny - vtop), vheight as u32);
            let inputs = [
                make_abs_mouse_input(nudge_norm_x, nudge_norm_y),
                make_abs_mouse_input(orig_norm_x, orig_norm_y),
            ];
            let sent = SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            );
            if sent == inputs.len() as u32 {
                Ok(())
            } else {
                Err(format!(
                    "SendInput wake nudge inserted {sent}/{} events (win32 error {})",
                    inputs.len(),
                    GetLastError()
                ))
            }
        } else {
            // Cursor is locked to a 1x1 clip rect; emit an absolute in-place move to avoid any
            // clamped displacement.
            let input = make_abs_mouse_input(orig_norm_x, orig_norm_y);
            let sent = SendInput(1, &raw const input, std::mem::size_of::<INPUT>() as i32);
            if sent == 1 {
                Ok(())
            } else {
                Err(format!(
                    "SendInput in-place wake move inserted {sent}/1 events (win32 error {})",
                    GetLastError()
                ))
            }
        }
    }
}

pub(crate) fn wake_display_detailed() -> Result<crate::privacy::WakeDisplayOutcome, String> {
    ensure_win_power_monitor_started();
    // SAFETY: One-shot `SetThreadExecutionState` (without `ES_CONTINUOUS`) resets display & system
    // idle timers cleanly without permanently inhibiting power management.
    unsafe {
        let prev = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        if prev == 0 {
            return Err(format!(
                "SetThreadExecutionState failed (win32 error {})",
                GetLastError()
            ));
        }
    }

    if crate::win_elevated::is_active_input_desktop_inaccessible() {
        return Ok(crate::privacy::windows_elevated_wake_verify_outcome(
            "secure desktop inaccessible",
            super::try_send_elevated_wake_nudge(),
        ));
    }

    match try_local_atomic_wake_nudge() {
        Ok(()) => Ok(crate::privacy::WakeDisplayOutcome::Woken),
        Err(local_err) => Ok(crate::privacy::windows_elevated_wake_verify_outcome(
            &local_err,
            super::try_send_elevated_wake_nudge(),
        )),
    }
}

pub(crate) fn wake_display_and_wait(timeout: Duration) -> Result<(), String> {
    ensure_win_power_monitor_started();
    let mut last_outcome = wake_display_detailed()?;
    if timeout.is_zero() {
        return Ok(());
    }
    let start = Instant::now();
    let mut repulsed = false;
    while start.elapsed() < timeout {
        if !WIN_DISPLAY_ASLEEP.load(Ordering::Acquire) {
            return Ok(());
        }
        if !repulsed && start.elapsed() >= Duration::from_millis(400) {
            repulsed = true;
            if let Ok(outcome) = wake_display_detailed() {
                last_outcome = outcome;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    crate::privacy::windows_wake_wait_result(
        WIN_DISPLAY_ASLEEP.load(Ordering::Acquire),
        &last_outcome,
    )
}

pub(crate) fn is_on_ac_power() -> bool {
    // SAFETY: Standard Win32 read-only power status query into zero-initialized stack struct.
    unsafe {
        let mut status: SYSTEM_POWER_STATUS = std::mem::zeroed();
        if GetSystemPowerStatus(&raw mut status) == 0 {
            return true;
        }
        crate::privacy::windows_ac_line_status_is_ac(status.ACLineStatus)
    }
}

pub(crate) fn is_display_asleep() -> bool {
    ensure_win_power_monitor_started();
    WIN_DISPLAY_ASLEEP.load(Ordering::Acquire)
}

pub(crate) fn local_screen_state() -> crate::privacy::ScreenPowerState {
    ensure_win_power_monitor_started();
    crate::privacy::ScreenPowerState {
        display_asleep: WIN_DISPLAY_ASLEEP.load(Ordering::Acquire),
        screen_locked: crate::win_elevated::is_active_input_desktop_inaccessible(),
    }
}

// ============================================================================
// 2. Lock Screen (LockWorkStation)
// ============================================================================

pub(crate) fn lock_screen() -> Result<(), String> {
    // SAFETY: Standard Win32 session lock call.
    unsafe {
        if LockWorkStation() == 0 {
            return Err(format!(
                "LockWorkStation failed (win32 error {})",
                GetLastError()
            ));
        }
        Ok(())
    }
}

// ============================================================================
// 3. Global Shortcuts (Dedicated RegisterHotKey message-pump thread)
// ============================================================================

enum HotkeyCmd {
    Register {
        os_id: i32,
        id: GlobalShortcutId,
        shortcut: GlobalShortcut,
        mods: u32,
        vk: u32,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Unregister {
        os_id: i32,
        reply: mpsc::SyncSender<()>,
    },
    UnregisterAll {
        reply: mpsc::SyncSender<()>,
    },
}

struct HotkeyThreadState {
    hwnd: usize,
    thread_id: u32,
    cmd_tx: mpsc::Sender<HotkeyCmd>,
    join: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for HotkeyThreadState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotkeyThreadState")
            .field("thread_id", &self.thread_id)
            .finish_non_exhaustive()
    }
}

static NEXT_WIN_HOTKEY_ID: AtomicI32 = AtomicI32::new(1);

pub(crate) struct WinHotkeyBackend {
    callback: GlobalShortcutCallback,
    worker: Option<HotkeyThreadState>,
    id_to_os: HashMap<GlobalShortcutId, i32>,
}

impl std::fmt::Debug for WinHotkeyBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinHotkeyBackend")
            .field("registered_count", &self.id_to_os.len())
            .finish_non_exhaustive()
    }
}

fn modifiers_to_win(m: ShortcutModifiers) -> u32 {
    let mut flags = MOD_NOREPEAT;
    if m.alt {
        flags |= MOD_ALT;
    }
    if m.ctrl {
        flags |= MOD_CONTROL;
    }
    if m.shift {
        flags |= MOD_SHIFT;
    }
    if m.meta {
        flags |= MOD_WIN;
    }
    flags
}

impl WinHotkeyBackend {
    pub(crate) fn new(callback: GlobalShortcutCallback) -> Self {
        Self {
            callback,
            worker: None,
            id_to_os: HashMap::new(),
        }
    }

    fn ensure_worker(&mut self) -> Result<&HotkeyThreadState, String> {
        if let Some(ref w) = self.worker {
            return Ok(w);
        }
        let (cmd_tx, cmd_rx) = mpsc::channel::<HotkeyCmd>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(usize, u32), String>>(1);
        let cb = Arc::clone(&self.callback);

        let join = thread::Builder::new()
            .name("unbezel-global-hotkey".to_owned())
            .spawn(move || run_win_hotkey_loop(&cmd_rx, &ready_tx, &cb))
            .map_err(|e| format!("failed to spawn Windows hotkey pump thread: {e}"))?;

        let (hwnd, thread_id) = ready_rx
            .recv()
            .map_err(|_| "Windows hotkey pump thread exited during startup".to_owned())??;

        self.worker = Some(HotkeyThreadState {
            hwnd,
            thread_id,
            cmd_tx,
            join: Some(join),
        });
        Ok(self.worker.as_ref().expect("worker just initialized"))
    }

    pub(crate) fn register(
        &mut self,
        id: GlobalShortcutId,
        shortcut: GlobalShortcut,
    ) -> Result<(), String> {
        let Some((vk, _extended)) = keycode_to_win_vk(shortcut.key) else {
            return Err(format!(
                "key {:?} has no Windows virtual-key mapping",
                shortcut.key
            ));
        };
        let mods = modifiers_to_win(shortcut.modifiers);
        let os_id = NEXT_WIN_HOTKEY_ID.fetch_add(1, Ordering::Relaxed);
        let worker = self.ensure_worker()?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);

        worker
            .cmd_tx
            .send(HotkeyCmd::Register {
                os_id,
                id,
                shortcut,
                mods,
                vk: u32::from(vk),
                reply: reply_tx,
            })
            .map_err(|_| "Windows hotkey pump thread stopped".to_owned())?;

        // SAFETY: `hwnd` is a live message-only window owned by the worker thread.
        unsafe {
            let _ = PostMessageW(worker.hwnd as HWND, WM_UNBEZEL_HOTKEY_CMD, 0, 0);
        }

        let res = reply_rx
            .recv()
            .map_err(|_| "Windows hotkey pump thread dropped registration reply".to_owned())?;
        if res.is_ok() {
            self.id_to_os.insert(id, os_id);
        }
        res
    }

    pub(crate) fn unregister(&mut self, id: GlobalShortcutId) {
        let Some(os_id) = self.id_to_os.remove(&id) else {
            return;
        };
        if let Some(ref worker) = self.worker {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            if worker
                .cmd_tx
                .send(HotkeyCmd::Unregister {
                    os_id,
                    reply: reply_tx,
                })
                .is_ok()
            {
                // SAFETY: `hwnd` is alive until `Drop` posts `WM_QUIT`.
                unsafe {
                    let _ = PostMessageW(worker.hwnd as HWND, WM_UNBEZEL_HOTKEY_CMD, 0, 0);
                }
                let _ = reply_rx.recv();
            }
        }
    }

    pub(crate) fn unregister_all(&mut self) {
        self.id_to_os.clear();
        if let Some(ref worker) = self.worker {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            if worker
                .cmd_tx
                .send(HotkeyCmd::UnregisterAll { reply: reply_tx })
                .is_ok()
            {
                // SAFETY: `hwnd` is alive until `Drop`.
                unsafe {
                    let _ = PostMessageW(worker.hwnd as HWND, WM_UNBEZEL_HOTKEY_CMD, 0, 0);
                }
                let _ = reply_rx.recv();
            }
        }
    }
}

impl Drop for WinHotkeyBackend {
    fn drop(&mut self) {
        self.unregister_all();
        if let Some(mut worker) = self.worker.take() {
            // SAFETY: Posting `WM_QUIT` terminates the pump loop cleanly so `UnregisterHotKey`
            // and `DestroyWindow` run on the owning thread.
            unsafe {
                let _ = PostThreadMessageW(worker.thread_id, WM_QUIT, 0, 0);
            }
            if let Some(join) = worker.join.take() {
                let _ = join.join();
            }
        }
    }
}

unsafe extern "system" fn hotkey_msg_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Standard default message forwarding for message-only helper window.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn run_win_hotkey_loop(
    cmd_rx: &mpsc::Receiver<HotkeyCmd>,
    ready_tx: &mpsc::SyncSender<Result<(usize, u32), String>>,
    callback: &GlobalShortcutCallback,
) {
    // SAFETY: Creates a private `HWND_MESSAGE` window owned strictly by this pump thread.
    unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let class_name = to_wide_nul("UnbezelGlobalHotkeyPump");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(hotkey_msg_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        let _ = RegisterClassW(&raw const wc);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            ptr::null_mut(),
            hinst,
            ptr::null(),
        );
        if hwnd.is_null() {
            let err = GetLastError();
            let _ = ready_tx.send(Err(format!(
                "CreateWindowExW(HWND_MESSAGE) failed (win32 error {err})"
            )));
            return;
        }
        let tid = GetCurrentThreadId();
        let _ = ready_tx.send(Ok((hwnd as usize, tid)));

        let mut active: HashMap<i32, (GlobalShortcutId, GlobalShortcut)> = HashMap::new();
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, ptr::null_mut(), 0, 0) > 0 {
            if msg.message == WM_HOTKEY {
                let os_id = msg.wParam as i32;
                if let Some(&(id, shortcut)) = active.get(&os_id) {
                    callback(GlobalShortcutEvent {
                        id,
                        shortcut,
                        timestamp_ms: current_timestamp_ms(),
                    });
                }
            } else if msg.message == WM_UNBEZEL_HOTKEY_CMD {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        HotkeyCmd::Register {
                            os_id,
                            id,
                            shortcut,
                            mods,
                            vk,
                            reply,
                        } => {
                            let ok = RegisterHotKey(hwnd, os_id, mods, vk);
                            if ok != 0 {
                                active.insert(os_id, (id, shortcut));
                                let _ = reply.send(Ok(()));
                            } else {
                                let err = GetLastError();
                                let _ = reply.send(Err(format!(
                                    "Win32 RegisterHotKey conflict/failure (error {err})"
                                )));
                            }
                        }
                        HotkeyCmd::Unregister { os_id, reply } => {
                            active.remove(&os_id);
                            let _ = UnregisterHotKey(hwnd, os_id);
                            let _ = reply.send(());
                        }
                        HotkeyCmd::UnregisterAll { reply } => {
                            for os_id in active.keys().copied() {
                                let _ = UnregisterHotKey(hwnd, os_id);
                            }
                            active.clear();
                            let _ = reply.send(());
                        }
                    }
                }
            } else {
                let _ = TranslateMessage(&raw const msg);
                let _ = DispatchMessageW(&raw const msg);
            }
        }

        for os_id in active.keys().copied() {
            let _ = UnregisterHotKey(hwnd, os_id);
        }
        let _ = DestroyWindow(hwnd);
    }
}

// ============================================================================
// 4. Privacy Curtain (WDA_EXCLUDEFROMCAPTURE + click-through + Esc×3 hook)
// ============================================================================

/// Queries the true Windows kernel `(major, minor, build)` version via `ntdll.dll!RtlGetVersion`.
///
/// Unlike `GetVersionExW`, `RtlGetVersion` is never spoofed by missing compatibility manifests,
/// which is critical before enabling `WDA_EXCLUDEFROMCAPTURE` (introduced in Windows 10 2004 /
/// build 19041; earlier builds silently fall back to `WDA_MONITOR` and black out screen capture).
fn query_windows_os_version() -> Option<(u32, u32, u32)> {
    type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;
    let ntdll_name = to_wide_nul("ntdll.dll");
    // SAFETY: `ntdll.dll` is permanently loaded in every Win32 process; `RtlGetVersion` fills the
    // caller-provided `OSVERSIONINFOW` struct whose size is initialized before the call.
    unsafe {
        let ntdll = GetModuleHandleW(ntdll_name.as_ptr());
        if ntdll.is_null() {
            return None;
        }
        let proc = GetProcAddress(ntdll, c"RtlGetVersion".as_ptr().cast())?;
        let rtl_get_version: RtlGetVersionFn = std::mem::transmute(proc);
        let mut info: OSVERSIONINFOW = std::mem::zeroed();
        info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
        if rtl_get_version(&raw mut info) == 0 {
            Some((info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber))
        } else {
            None
        }
    }
}

fn ensure_wda_exclude_from_capture_supported() -> Result<(), String> {
    let Some((major, minor, build)) = query_windows_os_version() else {
        return Err(format!(
            "Windows privacy curtain unavailable: failed to query OS build via RtlGetVersion (requires Windows 10 2004 / build >= {WIN10_2004_MIN_BUILD} for WDA_EXCLUDEFROMCAPTURE)"
        ));
    };
    if !windows_supports_exclude_from_capture(major, build) {
        return Err(format!(
            "Windows privacy curtain requires Windows 10 2004 (build >= {WIN10_2004_MIN_BUILD}) for WDA_EXCLUDEFROMCAPTURE; detected Windows {major}.{minor} (build {build})"
        ));
    }
    Ok(())
}

struct CurtainSignalState {
    hwnd: usize,
    thread_id: u32,
    exited: bool,
}

struct WinCurtainShared {
    hint_wide: Vec<u16>,
    curtain_hwnd: AtomicUsize,
    signal: Mutex<CurtainSignalState>,
    tracker: Mutex<TripleEscTracker>,
    on_escape: PrivacyEscapeCallback,
    escaped: AtomicBool,
}

impl std::fmt::Debug for WinCurtainShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinCurtainShared")
            .field("hwnd", &self.curtain_hwnd.load(Ordering::Acquire))
            .field("escaped", &self.escaped.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

static WIN_CURTAIN_SHARED: OnceLock<Mutex<Option<Arc<WinCurtainShared>>>> = OnceLock::new();

thread_local! {
    static THREAD_CURTAIN_SHARED: RefCell<Option<Arc<WinCurtainShared>>> = const { RefCell::new(None) };
}

fn win_curtain_slot() -> &'static Mutex<Option<Arc<WinCurtainShared>>> {
    WIN_CURTAIN_SHARED.get_or_init(|| Mutex::new(None))
}

fn clear_win_curtain_slot_if_current(target: &Arc<WinCurtainShared>) {
    let mut slot = win_curtain_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, target)) {
        *slot = None;
    }
}

fn current_thread_curtain() -> Option<Arc<WinCurtainShared>> {
    THREAD_CURTAIN_SHARED.with(|cell| cell.borrow().clone())
}

unsafe fn paint_curtain_window(hwnd: HWND) {
    // SAFETY: Caller invokes from `WM_PAINT` on the curtain window's owning GUI thread.
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &raw mut ps);
        if !hdc.is_null() {
            let mut rc: RECT = std::mem::zeroed();
            let _ = GetClientRect(hwnd, &raw mut rc);
            // Obsidian dark (#0D0F14 -> BGR 0x0014_0F0D).
            let brush = CreateSolidBrush(0x0014_0F0D);
            if !brush.is_null() {
                FillRect(hdc, &raw const rc, brush);
                DeleteObject(brush);
            }

            // Center the escape hint on the primary monitor rect (mapped into client coordinates)
            // so multi-monitor virtual desktops never split text across display bezels.
            let mut text_rc = rc;
            let primary_mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            if !primary_mon.is_null() {
                let mut mi: MONITORINFO = std::mem::zeroed();
                mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                let mut win_rc: RECT = std::mem::zeroed();
                if GetMonitorInfoW(primary_mon, &raw mut mi) != 0
                    && GetWindowRect(hwnd, &raw mut win_rc) != 0
                {
                    let candidate = RECT {
                        left: mi.rcMonitor.left - win_rc.left,
                        top: mi.rcMonitor.top - win_rc.top,
                        right: mi.rcMonitor.right - win_rc.left,
                        bottom: mi.rcMonitor.bottom - win_rc.top,
                    };
                    if candidate.right > candidate.left && candidate.bottom > candidate.top {
                        text_rc = candidate;
                    }
                }
            }

            let font_face = to_wide_nul("Segoe UI");
            let font = CreateFontW(
                -24,
                0,
                0,
                0,
                FW_MEDIUM as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                (DEFAULT_PITCH | FF_SWISS) as u32,
                font_face.as_ptr(),
            );
            let old_font = if font.is_null() {
                ptr::null_mut()
            } else {
                SelectObject(hdc, font)
            };
            SetBkMode(hdc, TRANSPARENT as i32);
            SetTextColor(hdc, 0x00F2_E3DC);

            let hint = current_thread_curtain()
                .map(|s| s.hint_wide.clone())
                .or_else(|| {
                    let guard = win_curtain_slot()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.as_ref().map(|s| s.hint_wide.clone())
                });
            if let Some(wide) = hint {
                let text_len = wide.len().saturating_sub(1) as i32;
                DrawTextW(
                    hdc,
                    wide.as_ptr(),
                    text_len,
                    &raw mut text_rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }

            if !old_font.is_null() {
                SelectObject(hdc, old_font);
            }
            if !font.is_null() {
                DeleteObject(font);
            }
        }
        EndPaint(hwnd, &raw const ps);
    }
}

unsafe extern "system" fn curtain_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Standard Win32 `WM_PAINT`/`WM_DISPLAYCHANGE`/`WM_CLOSE`/`WM_DESTROY` handler for
    // the privacy curtain window running strictly on the curtain's dedicated GUI thread.
    unsafe {
        match msg {
            WM_PAINT => {
                paint_curtain_window(hwnd);
                0
            }
            WM_DISPLAYCHANGE => {
                let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
                let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
                let _ = SetWindowPos(hwnd, HWND_TOPMOST, vx, vy, vw, vh, SWP_NOACTIVATE);
                let _ = InvalidateRect(hwnd, ptr::null(), 1);
                0
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                if let Some(shared) = current_thread_curtain() {
                    shared.curtain_hwnd.store(0, Ordering::Release);
                    let mut state = shared
                        .signal
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.hwnd = 0;
                }
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe extern "system" fn curtain_esc_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: Standard `WH_KEYBOARD_LL` callback inspecting `KBDLLHOOKSTRUCT` read-only.
    // Never invokes `on_escape` synchronously on the hook thread so Windows cannot unhook on
    // `LowLevelHooksTimeout` and `teardown()` can never deadlock waiting for thread exit.
    unsafe {
        if code >= 0 && (wparam as u32 == WM_KEYDOWN || wparam as u32 == WM_SYSKEYDOWN) {
            let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
            let is_injected = (kb.flags & LLKHF_INJECTED) != 0;
            if !is_injected && kb.vkCode == u32::from(VK_ESCAPE) {
                let shared_opt = current_thread_curtain().or_else(|| {
                    let guard = win_curtain_slot()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.clone()
                });
                let triggered = shared_opt.and_then(|shared| {
                    let mut tracker = shared
                        .tracker
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if tracker.record_press(Instant::now())
                        && !shared.escaped.swap(true, Ordering::AcqRel)
                    {
                        Some((
                            shared.curtain_hwnd.load(Ordering::Acquire),
                            Arc::clone(&shared.on_escape),
                        ))
                    } else {
                        None
                    }
                });
                if let Some((hwnd_raw, on_escape)) = triggered {
                    if hwnd_raw != 0 {
                        let _ = PostMessageW(hwnd_raw as HWND, WM_CLOSE, 0, 0);
                    }
                    let _ = thread::Builder::new()
                        .name("unbezel-curtain-escape".to_owned())
                        .spawn(move || on_escape());
                }
            }
        }
        CallNextHookEx(ptr::null_mut(), code, wparam, lparam)
    }
}

#[derive(Debug)]
pub(crate) struct WinPrivacyCurtain {
    shared: Arc<WinCurtainShared>,
    join: Option<JoinHandle<()>>,
    torn_down: bool,
}

impl WinPrivacyCurtain {
    pub(crate) fn enable(
        hint: &str,
        on_escape: PrivacyEscapeCallback,
    ) -> Result<Self, String> {
        ensure_wda_exclude_from_capture_supported()?;

        let shared = Arc::new(WinCurtainShared {
            hint_wide: to_wide_nul(hint),
            curtain_hwnd: AtomicUsize::new(0),
            signal: Mutex::new(CurtainSignalState {
                hwnd: 0,
                thread_id: 0,
                exited: false,
            }),
            tracker: Mutex::new(TripleEscTracker::default()),
            on_escape,
            escaped: AtomicBool::new(false),
        });
        {
            let mut slot = win_curtain_slot()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = Some(Arc::clone(&shared));
        }

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let shared_thread = Arc::clone(&shared);
        let join = match thread::Builder::new()
            .name("unbezel-privacy-curtain".to_owned())
            .spawn(move || run_win_curtain_thread(&shared_thread, &ready_tx))
        {
            Ok(join) => join,
            Err(e) => {
                clear_win_curtain_slot_if_current(&shared);
                return Err(format!("failed to spawn Windows privacy curtain thread: {e}"));
            }
        };

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                shared,
                join: Some(join),
                torn_down: false,
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                clear_win_curtain_slot_if_current(&shared);
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                clear_win_curtain_slot_if_current(&shared);
                Err("Windows privacy curtain thread terminated before ready".to_owned())
            }
        }
    }

    pub(crate) fn teardown(&mut self) {
        if self.torn_down {
            return;
        }
        self.torn_down = true;
        {
            let state = self
                .shared
                .signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.exited {
                // SAFETY: Holding `self.shared.signal` guarantees the curtain thread has not
                // exited yet (so `thread_id` cannot be recycled by the OS), and `state.hwnd` is
                // cleared inside `WM_DESTROY` before `DestroyWindow` finishes. `PostMessageW` and
                // `PostThreadMessageW` are asynchronous and never block or re-enter `WndProc`.
                unsafe {
                    if state.hwnd != 0 {
                        let _ = PostMessageW(state.hwnd as HWND, WM_CLOSE, 0, 0);
                    }
                    if state.thread_id != 0 {
                        let _ = PostThreadMessageW(state.thread_id, WM_QUIT, 0, 0);
                    }
                }
            }
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        clear_win_curtain_slot_if_current(&self.shared);
    }
}

impl Drop for WinPrivacyCurtain {
    fn drop(&mut self) {
        self.teardown();
    }
}

unsafe fn create_armed_win_curtain() -> Result<(HWND, HHOOK), String> {
    // SAFETY: Caller runs on the dedicated curtain GUI thread and destroys/unhooks on exit.
    unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let class_name = to_wide_nul("UnbezelPrivacyCurtainWindow");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(curtain_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        let _ = RegisterClassW(&raw const wc);

        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

        let title = to_wide_nul("Unbezel Privacy Curtain");
        // CRITICAL: `WS_EX_LAYERED` MUST accompany `WS_EX_TRANSPARENT` + `SetLayeredWindowAttributes`
        // so Windows actually passes pointer hits through the topmost curtain to desktop windows.
        // Omit `WS_VISIBLE` here so zero black frame can ever flash into screen capture before
        // `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` succeeds.
        let ex_style = WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_NOACTIVATE;
        let hwnd = CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            vx,
            vy,
            vw,
            vh,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        );
        if hwnd.is_null() {
            return Err(format!(
                "CreateWindowExW for privacy curtain failed (win32 error {})",
                GetLastError()
            ));
        }

        if SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) == 0 {
            let err = GetLastError();
            let _ = DestroyWindow(hwnd);
            return Err(format!(
                "SetLayeredWindowAttributes for privacy curtain failed (win32 error {err})"
            ));
        }

        // CRITICAL: Verify runtime OS >= Windows 10 2004 (build 19041) BEFORE calling
        // `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`. Pre-2004 builds can return non-zero
        // while silently falling back to `WDA_MONITOR` (painting a solid black box in capture).
        if let Err(err) = ensure_wda_exclude_from_capture_supported() {
            let _ = DestroyWindow(hwnd);
            return Err(err);
        }

        // CRITICAL: Exclude the curtain from DXGI / WGC / GDI screen capture BEFORE showing it.
        // If the OS build rejects `WDA_EXCLUDEFROMCAPTURE`, abort immediately so we never blind
        // the remote desktop stream.
        if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) == 0 {
            let err = GetLastError();
            let _ = DestroyWindow(hwnd);
            return Err(format!(
                "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed (win32 error {err})"
            ));
        }

        // CRITICAL: Install physical `Esc×3` emergency escape hook BEFORE showing the curtain.
        // Never leave a user behind an opaque fullscreen curtain without a verified escape hook.
        let hook: HHOOK = SetWindowsHookExW(WH_KEYBOARD_LL, Some(curtain_esc_hook), hinst, 0);
        if hook.is_null() {
            let err = GetLastError();
            let _ = DestroyWindow(hwnd);
            return Err(format!(
                "SetWindowsHookExW(WH_KEYBOARD_LL) for privacy curtain escape failed (win32 error {err})"
            ));
        }
        Ok((hwnd, hook))
    }
}

fn run_win_curtain_thread(
    shared: &Arc<WinCurtainShared>,
    ready_tx: &mpsc::SyncSender<Result<(), String>>,
) {
    struct ThreadCurtainCleanup<'a> {
        shared: &'a Arc<WinCurtainShared>,
    }
    impl Drop for ThreadCurtainCleanup<'_> {
        fn drop(&mut self) {
            self.shared.curtain_hwnd.store(0, Ordering::Release);
            {
                let mut state = self
                    .shared
                    .signal
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.hwnd = 0;
                state.thread_id = 0;
                state.exited = true;
            }
            THREAD_CURTAIN_SHARED.with(|cell| {
                *cell.borrow_mut() = None;
            });
            clear_win_curtain_slot_if_current(self.shared);
        }
    }

    THREAD_CURTAIN_SHARED.with(|cell| {
        *cell.borrow_mut() = Some(Arc::clone(shared));
    });
    let _cleanup = ThreadCurtainCleanup { shared };

    // SAFETY: Owns the curtain window and low-level Esc hook strictly on this dedicated GUI thread.
    unsafe {
        let (hwnd, hook) = match create_armed_win_curtain() {
            Ok(pair) => pair,
            Err(err) => {
                let _ = ready_tx.send(Err(err));
                return;
            }
        };

        let tid = GetCurrentThreadId();
        shared.curtain_hwnd.store(hwnd as usize, Ordering::Release);
        {
            let mut state = shared
                .signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.hwnd = hwnd as usize;
            state.thread_id = tid;
            state.exited = false;
        }

        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = UpdateWindow(hwnd);
        let _ = ready_tx.send(Ok(()));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, ptr::null_mut(), 0, 0) > 0 {
            let _ = TranslateMessage(&raw const msg);
            let _ = DispatchMessageW(&raw const msg);
        }

        // Mark exited under `signal` BEFORE destroying/exiting so concurrent `teardown()` never
        // posts to a destroyed HWND or recycled thread ID.
        let still_alive_hwnd = {
            let mut state = shared
                .signal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let h = state.hwnd;
            state.hwnd = 0;
            state.thread_id = 0;
            state.exited = true;
            h
        };
        shared.curtain_hwnd.store(0, Ordering::Release);

        let _ = UnhookWindowsHookEx(hook);
        if still_alive_hwnd != 0 {
            let _ = DestroyWindow(still_alive_hwnd as HWND);
        }
    }
}

// ============================================================================
// 5. Adaptive Display Profile Negotiation (EnumDisplaySettingsExW / ChangeDisplaySettingsExW)
// ============================================================================

#[derive(Clone)]
pub(crate) struct WinSavedDisplayMode {
    device_name: Vec<u16>,
    original_devmode: DEVMODEW,
}

impl std::fmt::Debug for WinSavedDisplayMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinSavedDisplayMode")
            .field("width", &self.original_devmode.dmPelsWidth)
            .field("height", &self.original_devmode.dmPelsHeight)
            .field("hz", &self.original_devmode.dmDisplayFrequency)
            .finish_non_exhaustive()
    }
}

impl WinSavedDisplayMode {
    pub(crate) fn restore(&self) -> Result<(), String> {
        // SAFETY: Applies the exact original `DEVMODEW` previously captured from Windows.
        unsafe {
            let dev_ptr = if self.device_name.is_empty() {
                ptr::null()
            } else {
                self.device_name.as_ptr()
            };
            let rc = ChangeDisplaySettingsExW(
                dev_ptr,
                &raw const self.original_devmode,
                ptr::null_mut(),
                0,
                ptr::null(),
            );
            if rc != DISP_CHANGE_SUCCESSFUL {
                return Err(format!(
                    "ChangeDisplaySettingsExW restore failed (DISP_CHANGE={rc})"
                ));
            }
            Ok(())
        }
    }
}

fn resolve_win_display_device(display_id: u32) -> Result<(u32, Vec<u16>), String> {
    // SAFETY: Standard read-only `EnumDisplayDevicesW` enumeration.
    unsafe {
        let mut attached: Vec<(bool, Vec<u16>)> = Vec::new();
        let mut idx = 0u32;
        loop {
            let mut dd: DISPLAY_DEVICEW = std::mem::zeroed();
            dd.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            if EnumDisplayDevicesW(ptr::null(), idx, &raw mut dd, 0) == 0 {
                break;
            }
            idx += 1;
            if (dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) == 0 {
                continue;
            }
            let is_primary = (dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE) != 0;
            let nul_pos = dd
                .DeviceName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(dd.DeviceName.len());
            let mut wide = dd.DeviceName[..nul_pos].to_vec();
            wide.push(0);
            attached.push((is_primary, wide));
        }

        crate::display_profile::resolve_ordered_win_display(&attached, display_id)
            .map(|(resolved_idx, name)| (resolved_idx, name.clone()))
    }
}

fn query_device_dpi_scale(device_name: &[u16]) -> f32 {
    struct Probe<'a> {
        target: &'a [u16],
        scale: f32,
    }

    unsafe extern "system" fn visit(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        // SAFETY: `EnumDisplayMonitors` supplies valid monitor handle and calls synchronously.
        unsafe {
            let probe = &mut *(data as *mut Probe<'_>);
            let mut info: MONITORINFOEXW = std::mem::zeroed();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(monitor, (&raw mut info.monitorInfo)) != 0 {
                let nul_pos = info
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(info.szDevice.len());
                let target_no_nul = probe.target.strip_suffix(&[0]).unwrap_or(probe.target);
                if &info.szDevice[..nul_pos] == target_no_nul {
                    let (mut dx, mut dy) = (96u32, 96u32);
                    if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dx, &raw mut dy) >= 0 {
                        probe.scale = (dx as f32 / 96.0).clamp(1.0, 4.0);
                    }
                    return 0;
                }
            }
            1
        }
    }

    let mut probe = Probe {
        target: device_name,
        scale: 1.0,
    };
    // SAFETY: `probe` outlives the synchronous monitor enumeration.
    unsafe {
        let _ = EnumDisplayMonitors(
            ptr::null_mut(),
            ptr::null(),
            Some(visit),
            (&raw mut probe) as LPARAM,
        );
    }
    probe.scale
}

fn devmode_to_info(dm: &DEVMODEW, scale: f32, mode_index: usize) -> DisplayModeInfo {
    let px_w = dm.dmPelsWidth;
    let px_h = dm.dmPelsHeight;
    let safe_scale = scale.clamp(1.0, 4.0);
    let log_w = ((px_w as f32) / safe_scale).round().max(1.0) as u32;
    let log_h = ((px_h as f32) / safe_scale).round().max(1.0) as u32;
    DisplayModeInfo {
        logical_width: log_w,
        logical_height: log_h,
        pixel_width: px_w,
        pixel_height: px_h,
        scale_factor: safe_scale,
        refresh_hz: f64::from(dm.dmDisplayFrequency),
        usable_for_desktop: dm.dmBitsPerPel >= 24
            && px_w >= MIN_SAFE_DISPLAY_WIDTH
            && px_h >= MIN_SAFE_DISPLAY_HEIGHT,
        mode_index,
    }
}

pub(crate) fn list_display_modes(display_id: u32) -> Result<Vec<DisplayModeInfo>, String> {
    let (_, _, modes) = query_display_modes_and_current(display_id)?;
    Ok(modes)
}

pub(crate) fn query_display_modes_and_current(
    display_id: u32,
) -> Result<(u32, DisplayModeInfo, Vec<DisplayModeInfo>), String> {
    let (resolved_id, device_name) = resolve_win_display_device(display_id)?;
    let scale = query_device_dpi_scale(&device_name);

    // SAFETY: Standard read-only `EnumDisplaySettingsExW` queries.
    unsafe {
        let mut current_dm: DEVMODEW = std::mem::zeroed();
        current_dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if EnumDisplaySettingsExW(
            device_name.as_ptr(),
            ENUM_CURRENT_SETTINGS,
            &raw mut current_dm,
            0,
        ) == 0
        {
            return Err("EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS) failed".to_owned());
        }
        let current = devmode_to_info(&current_dm, scale, usize::MAX);
        let cur_bpp = current_dm.dmBitsPerPel;
        let cur_orient = current_dm.Anonymous1.Anonymous2.dmDisplayOrientation;

        let mut modes = Vec::new();
        let mut i = 0u32;
        loop {
            let mut dm: DEVMODEW = std::mem::zeroed();
            dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            if EnumDisplaySettingsExW(device_name.as_ptr(), i, &raw mut dm, 0) == 0 {
                break;
            }
            let same_orient = dm.Anonymous1.Anonymous2.dmDisplayOrientation == cur_orient;
            if dm.dmBitsPerPel == cur_bpp && same_orient {
                let info = devmode_to_info(&dm, scale, i as usize);
                if info.usable_for_desktop
                    && info.logical_width >= MIN_SAFE_DISPLAY_WIDTH
                    && info.logical_height >= MIN_SAFE_DISPLAY_HEIGHT
                {
                    modes.push(info);
                }
            }
            i = i.saturating_add(1);
        }

        Ok((resolved_id, current, modes))
    }
}

pub(crate) fn apply_display_mode(
    display_id: u32,
    mode_index: usize,
) -> Result<WinSavedDisplayMode, String> {
    let (_, device_name) = resolve_win_display_device(display_id)?;

    // SAFETY: Captures exact original `DEVMODEW`, queries target mode by index, validates via
    // `CDS_TEST` first, and applies dynamically (without `CDS_UPDATEREGISTRY`) so hard crashes
    // never leave persistent registry overrides.
    unsafe {
        let mut orig_dm: DEVMODEW = std::mem::zeroed();
        orig_dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if EnumDisplaySettingsExW(
            device_name.as_ptr(),
            ENUM_CURRENT_SETTINGS,
            &raw mut orig_dm,
            0,
        ) == 0
        {
            return Err("EnumDisplaySettingsExW(ENUM_CURRENT_SETTINGS) failed".to_owned());
        }

        let mut target_dm: DEVMODEW = std::mem::zeroed();
        target_dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if EnumDisplaySettingsExW(device_name.as_ptr(), mode_index as u32, &raw mut target_dm, 0)
            == 0
        {
            return Err(format!(
                "EnumDisplaySettingsExW failed for mode_index {mode_index}"
            ));
        }
        target_dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;

        let test_rc = ChangeDisplaySettingsExW(
            device_name.as_ptr(),
            &raw const target_dm,
            ptr::null_mut(),
            CDS_TEST,
            ptr::null(),
        );
        if test_rc != DISP_CHANGE_SUCCESSFUL {
            return Err(format!(
                "ChangeDisplaySettingsExW(CDS_TEST) rejected mode {mode_index} (DISP_CHANGE={test_rc})"
            ));
        }

        let apply_rc = ChangeDisplaySettingsExW(
            device_name.as_ptr(),
            &raw const target_dm,
            ptr::null_mut(),
            0,
            ptr::null(),
        );
        if apply_rc != DISP_CHANGE_SUCCESSFUL {
            return Err(format!(
                "ChangeDisplaySettingsExW failed for mode {mode_index} (DISP_CHANGE={apply_rc})"
            ));
        }

        Ok(WinSavedDisplayMode {
            device_name,
            original_devmode: orig_dm,
        })
    }
}
