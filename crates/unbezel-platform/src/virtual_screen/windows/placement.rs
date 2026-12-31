//! A real extended desktop does not imply that launches follow the pointer.
//! Only consider new foreground windows during a visit to the virtual screen.
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Gdi::{
                GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint,
                MonitorFromWindow,
            },
        },
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, VK_LBUTTON, VK_LWIN, VK_RBUTTON, VK_RETURN, VK_RWIN,
            },
            WindowsAndMessaging::{
                EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow,
                GetWindow, GetWindowLongW, GetWindowPlacement, GetWindowRect, IsIconic,
                IsWindowVisible, IsZoomed, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOOWNERZORDER,
                SWP_NOSIZE, SWP_NOZORDER, SetWindowPlacement, SetWindowPos, WINDOWPLACEMENT,
                WPF_ASYNCWINDOWPLACEMENT, WS_CAPTION, WS_CHILD, WS_DISABLED, WS_EX_APPWINDOW,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_THICKFRAME,
            },
        },
    },
    core::BOOL,
};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(4);
const SETTLE: Duration = Duration::from_millis(120);

#[derive(Default)]
pub(super) struct Placement {
    visit: Option<Visit>,
}

struct Visit {
    known: HashSet<usize>,
    foreground: HWND,
    held: bool,
    launch: Option<Instant>,
    pending: Option<(Instant, bool)>,
}

impl Placement {
    pub(super) fn update(&mut self, inside: bool, target: RECT) -> Option<&'static str> {
        if !inside {
            self.visit = None;
            return None;
        }
        // Also accept a short down/up pair between two frames, e.g. a remote click.
        // Drain old transitions on entry. Never inspect typed characters.
        let mut pressed = false;
        for key in [VK_LBUTTON, VK_RBUTTON, VK_RETURN, VK_LWIN, VK_RWIN] {
            // SAFETY: read-only button state on the worker's interactive desktop.
            pressed |= unsafe { GetAsyncKeyState(i32::from(key.0)) } != 0;
        }
        // SAFETY: a disappearing foreground window is handled as a missed launch.
        let foreground = unsafe { GetForegroundWindow() };
        let Some(visit) = &mut self.visit else {
            self.visit = Some(Visit {
                known: visible_windows()?,
                foreground,
                held: pressed,
                launch: None,
                pending: None,
            });
            return None;
        };
        visit.update(Instant::now(), pressed, foreground, target)
    }
}

impl Visit {
    fn update(
        &mut self,
        now: Instant,
        pressed: bool,
        foreground: HWND,
        target: RECT,
    ) -> Option<&'static str> {
        if pressed && !self.held {
            self.launch = Some(now);
        }
        self.held = pressed;
        if foreground != self.foreground {
            self.foreground = foreground;
            self.pending = None;
            if !foreground.is_invalid()
                && self.known.insert(foreground.0 as usize)
                && self
                    .launch
                    .is_some_and(|t| now.duration_since(t) < LAUNCH_TIMEOUT)
            {
                self.pending = Some((now, false));
            }
        }
        let (since, verifying) = self.pending?;
        let age = now.duration_since(since);
        if age < SETTLE {
            return None;
        }
        // A packaged app (including Windows Settings) can be foreground before
        // its top-level frame is shown and uncloaked.
        let shown = visible(foreground);
        if !shown && age < Duration::from_secs(1) {
            return None;
        }
        self.pending = None;
        if !shown || !is_application(foreground) {
            return None;
        }
        let (source, destination) = monitors(foreground, target)?;
        if !verifying {
            self.launch = None;
        }
        if source.rcMonitor == target {
            return Some(if verifying {
                "window-moved"
            } else {
                "window-on-target"
            });
        }
        if verifying || !move_window(foreground, &source, &destination) {
            return Some("window-move-failed");
        }
        // ASYNCWINDOWPOS only acknowledges queueing. Confirm the actual monitor.
        self.pending = Some((now, true));
        None
    }
}

fn visible(hwnd: HWND) -> bool {
    let mut cloak = 0u32;
    // SAFETY: the output buffer is a DWORD and lives through the synchronous call.
    unsafe {
        IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloak).cast(),
                size_of::<u32>() as u32,
            )
            .is_ok()
            && cloak == 0
    }
}

fn visible_windows() -> Option<HashSet<usize>> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        if visible(hwnd) {
            // SAFETY: EnumWindows calls us synchronously with our private set.
            unsafe { &mut *(data.0 as *mut HashSet<usize>) }.insert(hwnd.0 as usize);
        }
        BOOL(1)
    }
    let mut windows = HashSet::new();
    // SAFETY: the set outlives every callback, with no other accesses during enumeration.
    unsafe { EnumWindows(Some(collect), LPARAM((&raw mut windows) as isize)) }.ok()?;
    Some(windows)
}

fn is_application(hwnd: HWND) -> bool {
    let mut class = [0; 128];
    // SAFETY: read only styles and the class name, never application content.
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if style & (WS_CHILD | WS_DISABLED).0 != 0
            || ex & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE).0 != 0
            || GetWindow(hwnd, GW_OWNER).is_ok()
        {
            return false;
        }
        let len = GetClassNameW(hwnd, &mut class) as usize;
        match String::from_utf16_lossy(&class[..len]).as_str() {
            ""
            | "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "#32768"
            | "#32770" => false,
            "ApplicationFrameWindow" => true,
            _ => {
                style & WS_CAPTION.0 == WS_CAPTION.0
                    || style & WS_THICKFRAME.0 != 0
                    || ex & WS_EX_APPWINDOW.0 != 0
            }
        }
    }
}

fn info(monitor: HMONITOR) -> Option<MONITORINFO> {
    let mut result = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: GetMonitorInfoW writes a size-tagged MONITORINFO.
    unsafe { GetMonitorInfoW(monitor, &raw mut result) }
        .as_bool()
        .then_some(result)
}

fn monitors(hwnd: HWND, target: RECT) -> Option<(MONITORINFO, MONITORINFO)> {
    let point = POINT {
        x: target.left,
        y: target.top,
    };
    // SAFETY: never fall back to the primary monitor after a topology change.
    unsafe {
        let dst = info(MonitorFromPoint(point, MONITOR_DEFAULTTONULL))?;
        let src = info(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL))?;
        (dst.rcMonitor == target).then_some((src, dst))
    }
}

fn translated(rect: RECT, from: RECT, to: RECT) -> RECT {
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let left = (to.left + (rect.left - from.left)).clamp(to.left, (to.right - width).max(to.left));
    let top = (to.top + (rect.top - from.top)).clamp(to.top, (to.bottom - height).max(to.top));
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

fn move_window(hwnd: HWND, src: &MONITORINFO, dst: &MONITORINFO) -> bool {
    // SAFETY: the caller checked visibility and ownership. Never wait on a foreign
    // window's message pump, force focus, or change which display is primary.
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &raw mut rect).is_err() {
            return false;
        }
        let flags = SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER;
        if IsZoomed(hwnd).as_bool() {
            let mut placement = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(hwnd, &raw mut placement).is_err() {
                return false;
            }
            // WINDOWPLACEMENT uses workspace coordinates, not GetWindowRect pixels.
            placement.rcNormalPosition =
                translated(placement.rcNormalPosition, src.rcMonitor, dst.rcMonitor);
            placement.flags |= WPF_ASYNCWINDOWPLACEMENT;
            if SetWindowPlacement(hwnd, &raw const placement).is_err() {
                return false;
            }
            // A maximized window keeps its current frame even after moving its
            // restore rectangle. Preserve the invisible borders outside rcWork.
            let from = src.rcWork;
            let to = dst.rcWork;
            return SetWindowPos(
                hwnd,
                None,
                to.left + (rect.left - from.left),
                to.top + (rect.top - from.top),
                (to.right - to.left) + (rect.right - from.right) - (rect.left - from.left),
                (to.bottom - to.top) + (rect.bottom - from.bottom) - (rect.top - from.top),
                flags,
            )
            .is_ok();
        }
        let next = translated(rect, src.rcWork, dst.rcWork);
        SetWindowPos(hwnd, None, next.left, next.top, 0, 0, flags | SWP_NOSIZE).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
        RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    #[test]
    fn placement_respects_staggered_work_areas_and_negative_origins() {
        let primary = rect(0, 50, 2560, 1390);
        let left = rect(-2560, -200, 2560, 1400);
        let right = rect(2560, 0, 1440, 900);
        let window = rect(200, 150, 850, 650);
        let moved = translated(window, primary, left);
        assert_eq!(moved, rect(-2360, -100, 850, 650));
        assert_eq!(translated(moved, left, primary), window);
        assert_eq!(
            translated(rect(1600, 850, 900, 500), primary, right),
            rect(3100, 400, 900, 500)
        );
        assert_eq!(
            translated(rect(0, 0, 1800, 1050), primary, right),
            rect(2560, 0, 1800, 1050)
        );
    }

    #[test]
    fn foreground_requires_a_recent_action_and_a_new_window_in_the_same_visit() {
        let mut visit = Visit {
            known: HashSet::from([1]),
            foreground: HWND::default(),
            held: false,
            launch: None,
            pending: None,
        };
        let mut now = Instant::now();
        let screen = RECT::default();
        let window = |id| HWND(std::ptr::without_provenance_mut(id));
        visit.update(now, false, window(2), screen);
        assert!(visit.pending.is_none());
        visit.update(now, true, window(1), screen);
        assert!(visit.pending.is_none());
        visit.update(now, false, window(3), screen);
        assert!(visit.pending.is_some());
        visit.update(now, false, window(1), screen);
        assert!(visit.pending.is_none());
        now += LAUNCH_TIMEOUT;
        visit.update(now, false, window(4), screen);
        assert!(visit.pending.is_none());
        visit.update(now, true, window(5), screen);
        let mut placement = Placement { visit: Some(visit) };
        placement.update(false, screen);
        assert!(placement.visit.is_none());
    }

    #[test]
    #[ignore = "requires two monitors; windows are created on a private, non-input desktop"]
    fn window_placement_on_private_desktop() {
        use windows::{
            Win32::{
                System::StationsAndDesktops::{
                    CloseDesktop, CreateDesktopW, DESKTOP_CONTROL_FLAGS, DESKTOP_CREATEWINDOW,
                    DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS, OpenDesktopW, SetThreadDesktop,
                },
                UI::HiDpi::{
                    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
                },
            },
            core::{HSTRING, PCWSTR},
        };

        // A windowing library can keep helper threads on the desktop. Give the
        // windows their own process so these references die before CloseDesktop.
        const OWNER: &str = "UNBEZEL_TEST_PLACEMENT_OWNER";
        let owner = std::env::var(OWNER)
            .ok()
            .map(|id| id.parse::<u32>().unwrap());
        let id = owner.unwrap_or_else(std::process::id);
        let name = HSTRING::from(format!("UnbezelPlacement-{id}"));
        let rights = DESKTOP_CREATEWINDOW.0 | DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0;
        let flags = DESKTOP_CONTROL_FLAGS::default();
        // SAFETY: never switch the input desktop, synthesize input, or change topology.
        unsafe {
            if owner.is_none() {
                let desktop =
                    CreateDesktopW(&name, PCWSTR::null(), None, flags, rights, None).unwrap();
                let result = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "window_placement_on_private_desktop",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env(OWNER, id.to_string())
                    .status();
                CloseDesktop(desktop).unwrap();
                assert!(result.unwrap().success());
                return;
            }
            let desktop = OpenDesktopW(&name, flags, false, rights).unwrap();
            SetThreadDesktop(desktop).unwrap();
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let primary = info(MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTONULL)).unwrap();
            let screen = primary.rcMonitor;
            let mut checked = false;
            for x in [screen.left - 1, screen.right] {
                if let Some(target) = info(MonitorFromPoint(
                    POINT { x, y: screen.top },
                    MONITOR_DEFAULTTONULL,
                )) {
                    check_moves(screen, target.rcMonitor);
                    checked = true;
                }
            }
            assert!(checked, "need an adjacent display");
        }
    }

    fn check_moves(screen: RECT, target: RECT) {
        use windows::{
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, SW_MAXIMIZE, SW_RESTORE, SW_SHOWNOACTIVATE,
                ShowWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
            },
            core::w,
        };
        // SAFETY: all windows belong to the calling thread on the private desktop.
        unsafe {
            for style in [WS_EX_TOOLWINDOW, WS_EX_NOACTIVATE] {
                let tool = CreateWindowExW(
                    style,
                    w!("STATIC"),
                    w!("Tool"),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    160,
                    80,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                assert!(!is_application(tool));
                DestroyWindow(tool).unwrap();
            }
            for zoomed in [false, true] {
                let window = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    w!("Unbezel test"),
                    WS_OVERLAPPEDWINDOW,
                    50,
                    70,
                    680,
                    430,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                let mut visit = Visit {
                    known: visible_windows().unwrap(),
                    foreground: HWND::default(),
                    held: false,
                    launch: None,
                    pending: None,
                };
                let _ = ShowWindow(
                    window,
                    if zoomed {
                        SW_MAXIMIZE
                    } else {
                        SW_SHOWNOACTIVATE
                    },
                );
                let (src, _) = monitors(window, target).unwrap();
                assert_eq!(src.rcMonitor, screen);
                assert!(visible(window));
                assert!(is_application(window));
                let now = Instant::now();
                let mut previous = Visit {
                    known: visible_windows().unwrap(),
                    foreground: HWND::default(),
                    held: false,
                    launch: None,
                    pending: None,
                };
                previous.update(now, true, window, target);
                assert!(previous.pending.is_none());
                assert_eq!(visit.update(now, true, window, target), None);
                assert_eq!(visit.update(now + SETTLE, false, window, target), None);
                let result = visit.update(now + 2 * SETTLE, false, window, target);
                let (after, _) = monitors(window, target).unwrap();
                eprintln!(
                    "maximized={zoomed} from={screen:?} to={:?} result={result:?}",
                    after.rcMonitor
                );
                assert_eq!(result, Some("window-moved"));
                assert!(visit.launch.is_none());
                assert_eq!(after.rcMonitor, target);
                assert_eq!(IsZoomed(window).as_bool(), zoomed);
                if zoomed {
                    let _ = ShowWindow(window, SW_RESTORE);
                    assert_eq!(monitors(window, target).unwrap().0.rcMonitor, target);
                }
                DestroyWindow(window).unwrap();
            }
        }
    }
}
