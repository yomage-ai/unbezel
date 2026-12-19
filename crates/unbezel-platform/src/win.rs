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

use std::{
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use unbezel_proto::{
    ButtonState, CapturedScreen, DisplaySpec, Edge, KeyCode, KeyState, MouseButton, PayloadOffer,
    ScreenCaptureRequest,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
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
            INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
            KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
            MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
            MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
            MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
        },
        Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP},
        WindowsAndMessaging::{
            CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos,
            GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowLongW, GetWindowRect,
            GetWindowTextW, GWL_EXSTYLE, HWND_TOPMOST, KBDLLHOOKSTRUCT, LLKHF_EXTENDED,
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
    latency::{HookDispatcher, HookLatencySnapshot, HookLatencyTracker},
    traits::{
        ClipboardBackend, EdgeCatcher, InputCapture, InputInjector, LocalClipboardMeta,
        PlatformBundle, PlatformEvent, ScreenCapture,
    },
};

const CF_UNICODETEXT: u32 = 13;
const EDGE_STRIP_PX: i32 = 4;

#[derive(Debug)]
struct HookRuntimeGlobals {
    dispatcher: HookDispatcher,
    clipboard: Arc<WinClipboardBackend>,
    clipboard_notify_tx: mpsc::SyncSender<()>,
    origin: Instant,
    locked: AtomicBool,
    shutdown: AtomicBool,
    virt_x: i32,
    virt_y: i32,
    anchor_x: AtomicI32,
    anchor_y: AtomicI32,
    last_x: AtomicI32,
    last_y: AtomicI32,
    has_last: AtomicBool,
    active_edge: AtomicU32, // 0=none, 1=Left, 2=Right, 3=Top, 4=Bottom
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
    let (virt_x, virt_y, virt_w, virt_h, prim_w, prim_h) = query_virtual_desktop_metrics();
    let display = query_primary_display();
    let (tx, rx) = mpsc::sync_channel(4096);
    let tracker = Arc::new(HookLatencyTracker::new());
    let dispatcher = HookDispatcher::new(tx, tracker);

    let clipboard = Arc::new(WinClipboardBackend::new());
    let (clipboard_notify_tx, clipboard_notify_rx) = mpsc::sync_channel::<()>(1);

    // Pin hardware cursor anchor inside the primary monitor center `(prim_w/2, prim_h/2)` so it is
    // always on a real monitor even in asymmetric/L-shaped multi-monitor topologies.
    let globals = Arc::new(HookRuntimeGlobals {
        dispatcher,
        clipboard: Arc::clone(&clipboard),
        clipboard_notify_tx,
        origin: Instant::now(),
        locked: AtomicBool::new(false),
        shutdown: AtomicBool::new(false),
        virt_x,
        virt_y,
        anchor_x: AtomicI32::new((prim_w / 2) as i32),
        anchor_y: AtomicI32::new((prim_h / 2) as i32),
        last_x: AtomicI32::new(0),
        last_y: AtomicI32::new(0),
        has_last: AtomicBool::new(false),
        active_edge: AtomicU32::new(0),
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

        let edge_hwnd = create_edge_catcher_window(hmod, virt_x, virt_y, screen_w, screen_h);
        let clipboard_listener_registered =
            !edge_hwnd.is_null() && AddClipboardFormatListener(edge_hwnd) != 0;
        let _ = ready_tx.send(Ok((tid, edge_hwnd as isize)));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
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
                        let dx = (raw_x - ax) as f32;
                        let dy = (raw_y - ay) as f32;
                        if dx != 0.0 || dy != 0.0 {
                            g.dispatcher.dispatch(PlatformEvent::PointerDelta {
                                dx_px: dx,
                                dy_px: dy,
                                now_ms,
                            });
                            // SAFETY: Keeps hardware cursor pinned near anchor while locked.
                            unsafe {
                                SetCursorPos(ax, ay);
                            }
                        }
                        return 1;
                    }
                    let x = raw_x - g.virt_x;
                    let y = raw_y - g.virt_y;
                    let (dx, dy) = if g.has_last.swap(true, Ordering::Relaxed) {
                        let px = g.last_x.swap(x, Ordering::Relaxed);
                        let py = g.last_y.swap(y, Ordering::Relaxed);
                        ((x - px) as f32, (y - py) as f32)
                    } else {
                        g.last_x.store(x, Ordering::Relaxed);
                        g.last_y.store(y, Ordering::Relaxed);
                        (0.0, 0.0)
                    };
                    g.dispatcher.dispatch(PlatformEvent::PointerMove {
                        x_px: x as f32,
                        y_px: y as f32,
                        dx_px: dx,
                        dy_px: dy,
                        now_ms,
                    });
                }
                WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
                | WM_MBUTTONUP => {
                    let (button, state) = match msg {
                        WM_LBUTTONDOWN => (MouseButton::Left, ButtonState::Down),
                        WM_LBUTTONUP => (MouseButton::Left, ButtonState::Up),
                        WM_RBUTTONDOWN => (MouseButton::Right, ButtonState::Down),
                        WM_RBUTTONUP => (MouseButton::Right, ButtonState::Up),
                        WM_MBUTTONDOWN => (MouseButton::Middle, ButtonState::Down),
                        _ => (MouseButton::Middle, ButtonState::Up),
                    };
                    g.dispatcher
                        .dispatch(PlatformEvent::MouseButton { button, state });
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
                    g.dispatcher.dispatch(PlatformEvent::Scroll { dx, dy, now_ms });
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
                let extended = (info.flags & LLKHF_EXTENDED) != 0;
                let key = win_vk_to_keycode(info.vkCode as u16, extended);
                let now_ms = g.origin.elapsed().as_millis() as u64;
                g.dispatcher.dispatch(PlatformEvent::Key {
                    code: key,
                    state,
                    now_ms,
                });
                if g.locked.load(Ordering::Acquire) {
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
            g.dispatcher.dispatch(PlatformEvent::EdgeFilesDropped {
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
    let mut last_emitted_seq: Option<u64> = None;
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
                    globals.dispatcher.dispatch(PlatformEvent::ClipboardChanged {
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
                    (rect.right - rect.left) >= screen_w && (rect.bottom - rect.top) >= screen_h
                } else {
                    false
                };
                (name, fs)
            }
        };

        if title != last_title || fullscreen != last_fullscreen {
            last_title.clone_from(&title);
            last_fullscreen = fullscreen;
            globals.dispatcher.dispatch(PlatformEvent::ForegroundApp {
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
        self.globals.locked.store(locked, Ordering::Release);
        if locked {
            let ax = self.globals.anchor_x.load(Ordering::Relaxed);
            let ay = self.globals.anchor_y.load(Ordering::Relaxed);
            // SAFETY: Moves local cursor to neutral center anchor while capturing remote deltas.
            unsafe {
                SetCursorPos(ax, ay);
            }
        }
        Ok(())
    }

    fn release_and_warp(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        self.globals.locked.store(false, Ordering::Release);
        let nx = x_px as i32;
        let ny = y_px as i32;
        self.globals.last_x.store(nx, Ordering::Relaxed);
        self.globals.last_y.store(ny, Ordering::Relaxed);
        self.globals.has_last.store(true, Ordering::Relaxed);
        let raw_x = self.globals.virt_x + nx;
        let raw_y = self.globals.virt_y + ny;
        // SAFETY: Warps cursor to the exact physical crossing entry point on local virtual desktop.
        unsafe {
            SetCursorPos(raw_x, raw_y);
        }
        Ok(())
    }

    fn hook_latency_snapshot(&self) -> HookLatencySnapshot {
        self.globals.dispatcher.tracker().snapshot()
    }
}

#[derive(Debug)]
struct WinInputInjector {
    display: DisplaySpec,
    virt_x: i32,
    virt_y: i32,
    held_keys: Mutex<Vec<KeyCode>>,
    held_buttons: Mutex<Vec<MouseButton>>,
}

impl WinInputInjector {
    fn new(display: DisplaySpec, virt_x: i32, virt_y: i32) -> Self {
        Self {
            display,
            virt_x,
            virt_y,
            held_keys: Mutex::new(Vec::with_capacity(16)),
            held_buttons: Mutex::new(Vec::with_capacity(8)),
        }
    }

    fn send_key_raw(code: KeyCode, state: KeyState) {
        let Some((vk, extended)) = keycode_to_win_vk(code) else {
            return;
        };
        let mut flags = if extended { KEYEVENTF_EXTENDEDKEY } else { 0 };
        if state == KeyState::Up {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        // SAFETY: Valid single `INPUT` struct passed to Win32 `SendInput`.
        unsafe {
            SendInput(1, &raw const input, size_of::<INPUT>() as i32);
        }
    }

    fn send_button_raw(button: MouseButton, state: ButtonState) {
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
        // SAFETY: Valid single `INPUT` struct passed to Win32 `SendInput`.
        unsafe {
            SendInput(1, &raw const input, size_of::<INPUT>() as i32);
        }
    }
}

impl InputInjector for WinInputInjector {
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: dx.round() as i32,
                    dy: dy.round() as i32,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        // SAFETY: Valid `INPUT` struct passed to Win32 `SendInput`.
        unsafe {
            SendInput(1, &raw const input, size_of::<INPUT>() as i32);
        }
        Ok(())
    }

    fn warp_absolute(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        let w = self.display.pixel_width.max(1) as f32;
        let h = self.display.pixel_height.max(1) as f32;
        let max_x = (w - 1.0).max(1.0);
        let max_y = (h - 1.0).max(1.0);
        let norm_x = ((x_px.clamp(0.0, max_x) * 65535.0) / max_x).round() as i32;
        let norm_y = ((y_px.clamp(0.0, max_y) * 65535.0) / max_y).round() as i32;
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
        // SAFETY: Valid `INPUT` struct passed to Win32 `SendInput`.
        unsafe {
            SendInput(1, &raw const input, size_of::<INPUT>() as i32);
        }
        Ok(())
    }

    fn scroll(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        if dy != 0.0 {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (dy * WHEEL_DELTA as f32).round() as i32 as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            // SAFETY: Valid `INPUT` struct passed to Win32 `SendInput`.
            unsafe {
                SendInput(1, &raw const input, size_of::<INPUT>() as i32);
            }
        }
        if dx != 0.0 {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (dx * WHEEL_DELTA as f32).round() as i32 as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            // SAFETY: Valid `INPUT` struct passed to Win32 `SendInput`.
            unsafe {
                SendInput(1, &raw const input, size_of::<INPUT>() as i32);
            }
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
        let mut inputs: Vec<INPUT> = Vec::with_capacity(text.len() * 2);
        for unit in text.encode_utf16() {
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
        if !inputs.is_empty() {
            // SAFETY: Valid contiguous slice of `INPUT` structs passed to Win32 `SendInput`.
            unsafe {
                SendInput(
                    inputs.len() as u32,
                    inputs.as_ptr(),
                    size_of::<INPUT>() as i32,
                );
            }
        }
        Ok(())
    }

    fn release_all(&self) -> Result<(), PlatformError> {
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
        // SAFETY: Read-only Win32 cursor coordinate query.
        unsafe {
            if GetCursorPos(&raw mut pt) != 0 {
                return ((pt.x - self.virt_x) as f32, (pt.y - self.virt_y) as f32);
            }
        }
        (0.0, 0.0)
    }

    fn held_keys(&self) -> Vec<KeyCode> {
        self.held_keys.lock().expect("keys lock").clone()
    }

    fn held_buttons(&self) -> Vec<MouseButton> {
        self.held_buttons.lock().expect("buttons lock").clone()
    }
}

/// Creates a standalone Windows clipboard backend without installing input hooks.
pub fn create_local_clipboard() -> Arc<dyn ClipboardBackend> {
    Arc::new(WinClipboardBackend::new())
}

#[derive(Debug, Default)]
struct WinClipboardCache {
    last_written_seq: Option<u64>,
    last_seen_seq: Option<u64>,
    last_meta: Option<LocalClipboardMeta>,
}

#[derive(Debug)]
struct WinClipboardBackend {
    png_format: u32,
    state: Mutex<WinClipboardCache>,
    pending_remote_offer: Mutex<Option<PayloadOffer>>,
}

impl WinClipboardBackend {
    fn new() -> Self {
        let name: Vec<u16> = "PNG\0".encode_utf16().collect();
        // SAFETY: Registers/queries standard Windows `"PNG"` clipboard format ID.
        let png_format = unsafe { RegisterClipboardFormatW(name.as_ptr()) };
        Self {
            png_format,
            state: Mutex::new(WinClipboardCache::default()),
            pending_remote_offer: Mutex::new(None),
        }
    }
}

impl ClipboardBackend for WinClipboardBackend {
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
                return Ok(None);
            }
            if cache.last_seen_seq == Some(seq) {
                return Ok(cache.last_meta.clone());
            }
            let has_text = IsClipboardFormatAvailable(CF_UNICODETEXT) != 0;
            let has_png = self.png_format != 0 && IsClipboardFormatAvailable(self.png_format) != 0;
            if !has_text && !has_png {
                cache.last_seen_seq = Some(seq);
                cache.last_meta = None;
                return Ok(None);
            }
            if OpenClipboard(ptr::null_mut()) == 0 {
                return Ok(None);
            }
            let mut mimes = Vec::new();
            let mut total_bytes = 0u64;
            if has_png {
                let h = GetClipboardData(self.png_format);
                if !h.is_null() {
                    total_bytes = total_bytes.max(GlobalSize(h) as u64);
                    mimes.push("image/png".to_owned());
                }
            }
            if has_text {
                let h = GetClipboardData(CF_UNICODETEXT);
                if !h.is_null() {
                    total_bytes = total_bytes.max(GlobalSize(h) as u64);
                    mimes.push("text/plain".to_owned());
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
            Ok(meta)
        }
    }

    fn read_local_bytes(&self, mime_type: &str) -> Result<Vec<u8>, PlatformError> {
        let _lock = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: Opens Win32 clipboard, locks global handle, copies out owned bytes, and closes.
        unsafe {
            if OpenClipboard(ptr::null_mut()) == 0 {
                return Err(PlatformError::Clipboard("OpenClipboard failed".to_owned()));
            }
            let res = if mime_type == "image/png" && self.png_format != 0 {
                read_global_clipboard_raw(self.png_format)
            } else if mime_type == "text/plain" {
                read_global_clipboard_utf16_as_utf8()
            } else {
                Err(PlatformError::Clipboard(format!(
                    "unsupported Windows clipboard mime `{mime_type}`"
                )))
            };
            CloseClipboard();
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
            let hmem = GlobalAlloc(GMEM_MOVEABLE, raw_bytes.len());
            if hmem.is_null() {
                CloseClipboard();
                return Err(PlatformError::Clipboard("GlobalAlloc failed".to_owned()));
            }
            let dst = GlobalLock(hmem).cast::<u8>();
            if dst.is_null() {
                CloseClipboard();
                return Err(PlatformError::Clipboard("GlobalLock failed".to_owned()));
            }
            ptr::copy_nonoverlapping(raw_bytes.as_ptr(), dst, raw_bytes.len());
            GlobalUnlock(hmem);
            let set_ok = !SetClipboardData(fmt, hmem).is_null();
            CloseClipboard();
            let new_seq = u64::from(GetClipboardSequenceNumber());
            cache.last_written_seq = Some(new_seq);
            cache.last_seen_seq = Some(new_seq);
            cache.last_meta = None;
            if !set_ok {
                return Err(PlatformError::Clipboard("SetClipboardData failed".to_owned()));
            }
        }
        Ok(())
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
        let rgba = capture_gdi_rgba(GdiBlitRect {
            src_x,
            src_y,
            src_w,
            src_h,
            dst_w: out_w,
            dst_h: out_h,
        })?;
        let bytes = encode_rgba_png(out_w, out_h, &rgba)?;
        let scale_factor = (out_w as f32) / (src_w.max(1) as f32);

        Ok(CapturedScreen {
            request_id: req.request_id,
            width: out_w,
            height: out_h,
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
