//! Windows taskbar-flash watcher via Win32 `RegisterShellHookWindow` (`SHELLHOOK` / `HSHELL_FLASH`).
//!
//! Privacy invariants:
//! - Strictly metadata-only: resolves flashing `HWND` -> PID (`GetWindowThreadProcessId`) ->
//!   executable path (`QueryFullProcessImageNameW`) -> curated app name / PE `ProductName` or
//!   `FileDescription` / humanized exe stem.
//! - NEVER calls `GetWindowTextW` / `GetWindowTextA` (zero chat window title capture).
//! - Requires zero MSIX/Package Identity and zero additional crate dependencies beyond the
//!   workspace's existing `windows-sys` 0.59 features.
//! - Uses a hidden top-level window (`hwndParent = NULL`, no `WS_VISIBLE`, `WS_EX_TOOLWINDOW |
//!   WS_EX_NOACTIVATE`) so `RegisterShellHookWindow` reliably receives shell hook notifications on
//!   Windows 10 & 11 without ever showing up in the taskbar or stealing focus.

#![allow(unsafe_code, clippy::cast_possible_wrap)]

use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::{OsStr, OsString, c_void},
    os::windows::ffi::{OsStrExt, OsStringExt},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, HWND, LPARAM, LRESULT, WPARAM},
    Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{
            GetCurrentProcessId, GetCurrentThreadId, OpenProcess,
            PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        },
    },
    UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DeregisterShellHookWindow, DestroyWindow,
        DispatchMessageW, EnumChildWindows, GetForegroundWindow, GetMessageW,
        GetWindowThreadProcessId, HSHELL_HIGHBIT, HSHELL_REDRAW, HSHELL_WINDOWACTIVATED,
        HSHELL_WINDOWDESTROYED, IsWindow, KillTimer, MSG, PostMessageW, PostQuitMessage,
        PostThreadMessageW, RegisterClassW, RegisterShellHookWindow, RegisterWindowMessageW,
        SetTimer, TranslateMessage, WM_CLOSE, WM_DESTROY, WM_QUIT, WM_TIMER, WNDCLASSW,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    },
};

use crate::{
    app_alert::{
        AppAlertCallback, AppAlertWatcherConfig, BadgeDiffTracker, LocalAppAlertEvent,
        derive_windows_app_identity,
    },
    error::PlatformError,
};

/// `HSHELL_FLASH` (`HSHELL_REDRAW | HSHELL_HIGHBIT` = `0x8006`).
const HSHELL_FLASH: usize = (HSHELL_REDRAW | HSHELL_HIGHBIT) as usize;
/// `HSHELL_RUDEAPPACTIVATED` (`HSHELL_WINDOWACTIVATED | HSHELL_HIGHBIT` = `0x8004`).
const HSHELL_RUDEAPPACTIVATED: usize = (HSHELL_WINDOWACTIVATED | HSHELL_HIGHBIT) as usize;
const HSHELL_ACTIVATED: usize = HSHELL_WINDOWACTIVATED as usize;
const HSHELL_DESTROYED: usize = HSHELL_WINDOWDESTROYED as usize;

const TIMER_ID_FOREGROUND_CHECK: usize = 1;
const FOREGROUND_CHECK_INTERVAL_MS: u32 = 1000;
const IDENTITY_CACHE_MAX_ENTRIES: usize = 256;
const MAX_PE_VERSION_INFO_BYTES: u32 = 4 * 1024 * 1024;

fn to_wide_nul(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

struct WinWatcherThreadState {
    shell_hook_msg: u32,
    self_pid: u32,
    tracker: BadgeDiffTracker,
    callback: AppAlertCallback,
    flashed_hwnds: HashMap<String, Vec<usize>>,
    identity_cache: HashMap<String, Option<(String, String)>>,
    timer_armed: bool,
    hwnd_destroyed: bool,
}

thread_local! {
    static WIN_ALERT_STATE: RefCell<Option<WinWatcherThreadState>> = const { RefCell::new(None) };
}

struct ThreadStateReset;
impl Drop for ThreadStateReset {
    fn drop(&mut self) {
        WIN_ALERT_STATE.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

/// Native Windows `SHELLHOOK` taskbar-flash watcher managed by [`crate::app_alert::AppAlertWatcher`].
pub(crate) struct WinAppAlertWatcher {
    hwnd: AtomicUsize,
    thread_id: AtomicU32,
    running: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for WinAppAlertWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinAppAlertWatcher")
            .field("running", &self.is_running())
            .finish_non_exhaustive()
    }
}

impl WinAppAlertWatcher {
    pub(crate) fn start(
        config: AppAlertWatcherConfig,
        callback: AppAlertCallback,
    ) -> Result<Self, PlatformError> {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(usize, u32), String>>(1);
        let running = Arc::new(AtomicBool::new(true));
        let thread_running = Arc::clone(&running);
        let debounce_window = config.debounce_window;

        let join = thread::Builder::new()
            .name("unbezel-app-alert-win".to_owned())
            .spawn(move || {
                run_win_alert_loop(debounce_window, callback, &ready_tx, &thread_running);
            })
            .map_err(|e| {
                PlatformError::Os(format!("failed to spawn Windows app-alert thread: {e}"))
            })?;

        let (hwnd, thread_id) = match ready_rx.recv() {
            Ok(Ok(ids)) => ids,
            Ok(Err(msg)) => {
                let _ = join.join();
                return Err(PlatformError::Os(msg));
            }
            Err(_) => {
                let _ = join.join();
                return Err(PlatformError::Os(
                    "Windows app-alert watcher thread exited during startup".to_owned(),
                ));
            }
        };

        Ok(Self {
            hwnd: AtomicUsize::new(hwnd),
            thread_id: AtomicU32::new(thread_id),
            running,
            join: Some(join),
        })
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub(crate) fn stop(&mut self) {
        let hwnd = self.hwnd.swap(0, Ordering::AcqRel);
        let tid = self.thread_id.swap(0, Ordering::AcqRel);
        // SAFETY: Posting `WM_CLOSE` to our watcher window (and `WM_QUIT` to its thread queue)
        // wakes `GetMessageW` cleanly so deregistration and `DestroyWindow` run on the owning thread.
        unsafe {
            if hwnd != 0 {
                let _ = PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
            }
            if tid != 0 {
                let _ = PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.running.store(false, Ordering::Release);
    }
}

impl Drop for WinAppAlertWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

struct RunningReset<'a>(&'a AtomicBool);
impl Drop for RunningReset<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn run_win_alert_loop(
    debounce_window: std::time::Duration,
    callback: AppAlertCallback,
    ready_tx: &mpsc::SyncSender<Result<(usize, u32), String>>,
    running: &AtomicBool,
) {
    let _running_reset = RunningReset(running);
    let _tls_reset = ThreadStateReset;

    // SAFETY: Creates a private hidden top-level window strictly owned by this watcher thread,
    // registers it for `SHELLHOOK` events, pumps messages until `WM_CLOSE`/`WM_QUIT`, and tears
    // down shell hook registration + window handle cleanly before exit.
    unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let class_name = to_wide_nul("UnbezelAppAlertShellHook");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(app_alert_wndproc),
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

        // Hidden top-level window (NOT `HWND_MESSAGE`) so Windows Shell broadcasts `SHELLHOOK`
        // messages reliably while remaining invisible, non-activating, and absent from the taskbar.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class_name.as_ptr(),
            ptr::null(),
            0,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        );
        if hwnd.is_null() {
            let err = GetLastError();
            let _ = ready_tx.send(Err(format!(
                "CreateWindowExW for app-alert watcher failed (win32 error {err})"
            )));
            return;
        }

        let shell_hook_name = to_wide_nul("SHELLHOOK");
        let shell_hook_msg = RegisterWindowMessageW(shell_hook_name.as_ptr());
        if shell_hook_msg == 0 {
            let err = GetLastError();
            let _ = DestroyWindow(hwnd);
            let _ = ready_tx.send(Err(format!(
                "RegisterWindowMessageW(\"SHELLHOOK\") failed (win32 error {err})"
            )));
            return;
        }

        if RegisterShellHookWindow(hwnd) == 0 {
            let err = GetLastError();
            let _ = DestroyWindow(hwnd);
            let _ = ready_tx.send(Err(format!(
                "RegisterShellHookWindow failed (win32 error {err})"
            )));
            return;
        }

        let self_pid = GetCurrentProcessId();
        WIN_ALERT_STATE.with(|slot| {
            *slot.borrow_mut() = Some(WinWatcherThreadState {
                shell_hook_msg,
                self_pid,
                tracker: BadgeDiffTracker::new(debounce_window),
                callback,
                flashed_hwnds: HashMap::new(),
                identity_cache: HashMap::new(),
                timer_armed: false,
                hwnd_destroyed: false,
            });
        });

        let tid = GetCurrentThreadId();
        let _ = ready_tx.send(Ok((hwnd as usize, tid)));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, ptr::null_mut(), 0, 0) > 0 {
            let _ = TranslateMessage(&raw const msg);
            let _ = DispatchMessageW(&raw const msg);
        }

        let (timer_armed, hwnd_destroyed) = WIN_ALERT_STATE.with(|slot| {
            slot.borrow()
                .as_ref()
                .map_or((false, false), |s| (s.timer_armed, s.hwnd_destroyed))
        });
        if timer_armed && !hwnd_destroyed {
            let _ = KillTimer(hwnd, TIMER_ID_FOREGROUND_CHECK);
        }
        if !hwnd_destroyed {
            let _ = DeregisterShellHookWindow(hwnd);
            let _ = DestroyWindow(hwnd);
        }
    }
}

unsafe extern "system" fn app_alert_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Guard FFI boundary with `catch_unwind` so a Rust panic can never unwind across Win32.
    let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: Runs strictly on the watcher thread that owns `hwnd`.
        unsafe { handle_wndproc_message(hwnd, msg, wparam, lparam) }
    }));
    match handled {
        Ok(Some(res)) => res,
        Ok(None) | Err(_) => {
            // SAFETY: Standard fallback message handler.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

unsafe fn handle_wndproc_message(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    match msg {
        WM_CLOSE => {
            // SAFETY: Deregister shell hook and kill timer before destroying `hwnd`.
            unsafe {
                WIN_ALERT_STATE.with(|slot| {
                    if let Some(ref mut state) = *slot.borrow_mut()
                        && state.timer_armed
                    {
                        let _ = KillTimer(hwnd, TIMER_ID_FOREGROUND_CHECK);
                        state.timer_armed = false;
                    }
                });
                let _ = DeregisterShellHookWindow(hwnd);
                let _ = DestroyWindow(hwnd);
            }
            return Some(0);
        }
        WM_DESTROY => {
            WIN_ALERT_STATE.with(|slot| {
                if let Some(ref mut state) = *slot.borrow_mut() {
                    state.hwnd_destroyed = true;
                    state.timer_armed = false;
                }
            });
            // SAFETY: Terminates `GetMessageW` cleanly on the watcher thread.
            unsafe {
                PostQuitMessage(0);
            }
            return Some(0);
        }
        WM_TIMER if wparam == TIMER_ID_FOREGROUND_CHECK => {
            let (callback, events) = collect_timer_events(hwnd);
            if let Some(cb) = callback {
                for ev in events {
                    cb(ev);
                }
            }
            return Some(0);
        }
        _ => {}
    }

    let is_shell_hook = WIN_ALERT_STATE.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|s| s.shell_hook_msg != 0 && msg == s.shell_hook_msg)
    });
    if is_shell_hook {
        let (callback, events) = collect_shell_hook_events(hwnd, wparam, lparam);
        if let Some(cb) = callback {
            for ev in events {
                cb(ev);
            }
        }
        return Some(0);
    }

    None
}

fn collect_shell_hook_events(
    watcher_hwnd: HWND,
    wparam: WPARAM,
    lparam: LPARAM,
) -> (Option<AppAlertCallback>, Vec<LocalAppAlertEvent>) {
    WIN_ALERT_STATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(ref mut state) = *guard else {
            return (None, Vec::new());
        };
        let mut events = Vec::new();
        let target_hwnd = lparam as usize as HWND;

        match wparam {
            HSHELL_FLASH => {
                if !target_hwnd.is_null() {
                    // Ignore flashes on the window (or app) the user is already focused on.
                    // SAFETY: Read-only Win32 foreground handle query.
                    let fg = unsafe { GetForegroundWindow() };
                    if fg != target_hwnd
                        && let Some((app_id, app_name)) = resolve_hwnd_identity(
                            target_hwnd,
                            state.self_pid,
                            &mut state.identity_cache,
                        )
                    {
                        let fg_same_app = !fg.is_null()
                            && resolve_hwnd_identity(fg, state.self_pid, &mut state.identity_cache)
                                .is_some_and(|(fg_id, _)| fg_id == app_id);
                        if !fg_same_app {
                            if let Some(ev) =
                                state
                                    .tracker
                                    .record_flash(&app_id, &app_name, Instant::now())
                            {
                                events.push(ev);
                            }
                            if state.tracker.is_active(&app_id) {
                                let entry = state.flashed_hwnds.entry(app_id).or_default();
                                let raw_hwnd = target_hwnd as usize;
                                if !entry.contains(&raw_hwnd) && entry.len() < 16 {
                                    entry.push(raw_hwnd);
                                }
                            }
                            sync_foreground_timer(watcher_hwnd, state);
                        }
                    }
                }
            }
            HSHELL_ACTIVATED | HSHELL_RUDEAPPACTIVATED => {
                let active_hwnd = if target_hwnd.is_null() {
                    // SAFETY: Read-only Win32 foreground handle query.
                    unsafe { GetForegroundWindow() }
                } else {
                    target_hwnd
                };
                if !active_hwnd.is_null()
                    && let Some((app_id, _)) = resolve_hwnd_identity(
                        active_hwnd,
                        state.self_pid,
                        &mut state.identity_cache,
                    )
                    && let Some(ev) = state.tracker.record_app_activated(&app_id)
                {
                    state.flashed_hwnds.remove(&app_id);
                    events.push(ev);
                    sync_foreground_timer(watcher_hwnd, state);
                }
            }
            HSHELL_DESTROYED => {
                let destroyed_raw = target_hwnd as usize;
                if destroyed_raw != 0 {
                    let mut emptied = Vec::new();
                    for (app_id, hwnds) in &mut state.flashed_hwnds {
                        hwnds.retain(|&h| h != destroyed_raw);
                        if hwnds.is_empty() {
                            emptied.push(app_id.clone());
                        }
                    }
                    for app_id in emptied {
                        state.flashed_hwnds.remove(&app_id);
                        if let Some(ev) = state.tracker.record_app_dismissed(&app_id) {
                            events.push(ev);
                        }
                    }
                    sync_foreground_timer(watcher_hwnd, state);
                }
            }
            _ => {}
        }

        let cb = if events.is_empty() {
            None
        } else {
            Some(Arc::clone(&state.callback))
        };
        (cb, events)
    })
}

fn collect_timer_events(watcher_hwnd: HWND) -> (Option<AppAlertCallback>, Vec<LocalAppAlertEvent>) {
    WIN_ALERT_STATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(ref mut state) = *guard else {
            return (None, Vec::new());
        };
        let mut events = Vec::new();

        // 1. Dismiss if a previously flashed app is now foreground (covers cases where
        //    `HSHELL_WINDOWACTIVATED` was skipped by elevation/UWP transitions).
        // SAFETY: Read-only Win32 foreground handle query.
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_null()
            && let Some((app_id, _)) =
                resolve_hwnd_identity(fg, state.self_pid, &mut state.identity_cache)
            && let Some(ev) = state.tracker.record_app_activated(&app_id)
        {
            state.flashed_hwnds.remove(&app_id);
            events.push(ev);
        }

        // 2. Dismiss any flashed app whose tracked top-level windows have all closed.
        let mut closed_apps = Vec::new();
        for (app_id, hwnds) in &mut state.flashed_hwnds {
            // SAFETY: `IsWindow` safely validates any arbitrary `HWND` value.
            hwnds.retain(|&h| unsafe { IsWindow(h as HWND) != 0 });
            if hwnds.is_empty() {
                closed_apps.push(app_id.clone());
            }
        }
        for app_id in closed_apps {
            state.flashed_hwnds.remove(&app_id);
            if let Some(ev) = state.tracker.record_app_dismissed(&app_id) {
                events.push(ev);
            }
        }

        sync_foreground_timer(watcher_hwnd, state);

        let cb = if events.is_empty() {
            None
        } else {
            Some(Arc::clone(&state.callback))
        };
        (cb, events)
    })
}

fn sync_foreground_timer(watcher_hwnd: HWND, state: &mut WinWatcherThreadState) {
    let want_timer = state.tracker.active_count() > 0 && !state.hwnd_destroyed;
    if want_timer && !state.timer_armed {
        // SAFETY: `watcher_hwnd` is owned by the current thread.
        if unsafe {
            SetTimer(
                watcher_hwnd,
                TIMER_ID_FOREGROUND_CHECK,
                FOREGROUND_CHECK_INTERVAL_MS,
                None,
            )
        } != 0
        {
            state.timer_armed = true;
        }
    } else if !want_timer && state.timer_armed {
        // SAFETY: `watcher_hwnd` is owned by the current thread.
        unsafe {
            let _ = KillTimer(watcher_hwnd, TIMER_ID_FOREGROUND_CHECK);
        }
        state.timer_armed = false;
    }
}

struct UwpChildSearch {
    host_pid: u32,
    child_pid: u32,
}

unsafe extern "system" fn find_uwp_child_pid_proc(child: HWND, lparam: LPARAM) -> i32 {
    // SAFETY: `lparam` points to a live stack-allocated `UwpChildSearch` during `EnumChildWindows`.
    unsafe {
        let search = &mut *(lparam as *mut UwpChildSearch);
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(child, &raw mut pid);
        if pid != 0 && pid != search.host_pid {
            search.child_pid = pid;
            return 0; // Found hosted UWP app process; stop enumerating.
        }
        1
    }
}

fn query_process_image_path_wide(pid: u32) -> Option<Vec<u16>> {
    // SAFETY: Read-only Win32 `OpenProcess` + `QueryFullProcessImageNameW` + `CloseHandle`.
    unsafe {
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(proc, 0, buf.as_mut_ptr(), &raw mut len);
        let _ = CloseHandle(proc);
        if ok == 0 || len == 0 {
            return None;
        }
        buf.truncate(len as usize);
        buf.push(0); // Ensure trailing NUL for `GetFileVersionInfoSizeW`.
        Some(buf)
    }
}

/// Reads optional PE `ProductName` or `FileDescription` without ever inspecting window titles.
fn query_pe_app_description(exe_path_wide_nul: &[u16]) -> Option<String> {
    // SAFETY: Read-only `version.dll` queries bounded strictly within the allocated `data` vector.
    unsafe {
        let mut handle: u32 = 0;
        let size = GetFileVersionInfoSizeW(exe_path_wide_nul.as_ptr(), &raw mut handle);
        if size == 0 || size > MAX_PE_VERSION_INFO_BYTES {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        if GetFileVersionInfoW(
            exe_path_wide_nul.as_ptr(),
            0,
            size,
            data.as_mut_ptr().cast::<c_void>(),
        ) == 0
        {
            return None;
        }

        let mut lang_cp_candidates: Vec<(u16, u16)> = Vec::with_capacity(3);
        let trans_query = to_wide_nul(r"\VarFileInfo\Translation");
        let mut trans_ptr: *mut c_void = ptr::null_mut();
        let mut trans_len: u32 = 0;
        if VerQueryValueW(
            data.as_ptr().cast::<c_void>(),
            trans_query.as_ptr(),
            &raw mut trans_ptr,
            &raw mut trans_len,
        ) != 0
            && !trans_ptr.is_null()
            && trans_len >= 4
            && ptr_range_within_slice(&data, trans_ptr.cast::<u8>(), 4)
        {
            let lang = ptr::read_unaligned(trans_ptr.cast::<u16>());
            let cp = ptr::read_unaligned(trans_ptr.cast::<u16>().add(1));
            lang_cp_candidates.push((lang, cp));
        }
        // Standard fallbacks (zh-CN Unicode, en-US Unicode).
        lang_cp_candidates.push((0x0804, 0x04b0));
        lang_cp_candidates.push((0x0409, 0x04b0));

        for (lang, cp) in lang_cp_candidates {
            for field in ["ProductName", "FileDescription"] {
                let subblock = to_wide_nul(&format!(r"\StringFileInfo\{lang:04x}{cp:04x}\{field}"));
                let mut val_ptr: *mut c_void = ptr::null_mut();
                let mut val_units: u32 = 0;
                if VerQueryValueW(
                    data.as_ptr().cast::<c_void>(),
                    subblock.as_ptr(),
                    &raw mut val_ptr,
                    &raw mut val_units,
                ) != 0
                    && !val_ptr.is_null()
                    && val_units > 0
                {
                    let byte_len = (val_units as usize).saturating_mul(std::mem::size_of::<u16>());
                    if !ptr_range_within_slice(&data, val_ptr.cast::<u8>(), byte_len) {
                        continue;
                    }
                    let mut utf16 = Vec::with_capacity(val_units as usize);
                    let src = val_ptr.cast::<u16>();
                    for i in 0..(val_units as usize) {
                        let unit = ptr::read_unaligned(src.add(i));
                        if unit == 0 {
                            break;
                        }
                        utf16.push(unit);
                    }
                    if !utf16.is_empty() {
                        let text = String::from_utf16_lossy(&utf16);
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            return Some(trimmed.to_owned());
                        }
                    }
                }
            }
        }
        None
    }
}

fn ptr_range_within_slice(buf: &[u8], ptr: *const u8, len: usize) -> bool {
    let base = buf.as_ptr() as usize;
    let end = base.saturating_add(buf.len());
    let start = ptr as usize;
    let Some(stop) = start.checked_add(len) else {
        return false;
    };
    start >= base && stop <= end
}

fn resolve_hwnd_identity(
    hwnd: HWND,
    self_pid: u32,
    identity_cache: &mut HashMap<String, Option<(String, String)>>,
) -> Option<(String, String)> {
    // SAFETY: Read-only Win32 PID lookup; `GetWindowThreadProcessId` validates `hwnd`.
    let mut pid: u32 = 0;
    let tid = unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
    if tid == 0 || pid == 0 || pid == self_pid {
        return None;
    }

    let mut path_wide = query_process_image_path_wide(pid)?;
    let mut path_str = OsString::from_wide(&path_wide[..path_wide.len().saturating_sub(1)])
        .to_string_lossy()
        .into_owned();

    // If the flashing window is hosted by Windows' UWP frame host, resolve the hosted UWP child
    // window's PID so we attribute alerts to the real app (e.g., `whatsapp.exe`) without ever
    // reading any window titles.
    if path_str
        .rsplit(['\\', '/'])
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("applicationframehost.exe"))
    {
        let mut search = UwpChildSearch {
            host_pid: pid,
            child_pid: 0,
        };
        // SAFETY: `EnumChildWindows` synchronously invokes `find_uwp_child_pid_proc` before returning.
        unsafe {
            let _ = EnumChildWindows(
                hwnd,
                Some(find_uwp_child_pid_proc),
                (&raw mut search) as LPARAM,
            );
        }
        if search.child_pid == self_pid {
            return None;
        }
        if search.child_pid != 0
            && let Some(child_wide) = query_process_image_path_wide(search.child_pid)
        {
            path_str = OsString::from_wide(&child_wide[..child_wide.len().saturating_sub(1)])
                .to_string_lossy()
                .into_owned();
            path_wide = child_wide;
        }
    }

    let cache_key = path_str.to_ascii_lowercase();
    if let Some(cached) = identity_cache.get(&cache_key) {
        return cached.clone();
    }

    let pe_desc = query_pe_app_description(&path_wide);
    let identity = derive_windows_app_identity(&path_str, pe_desc.as_deref());
    if identity_cache.len() >= IDENTITY_CACHE_MAX_ENTRIES {
        identity_cache.clear();
    }
    identity_cache.insert(cache_key, identity.clone());
    identity
}
