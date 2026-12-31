//! Run the mirror in a separate, non-elevated process. The parent holds the
//! write side of a pipe. Even a killed GUI closes it, allowing topology cleanup.
#![allow(unsafe_code)]
use super::{Side, Status};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::windows::{
        io::{FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{POINT, RECT},
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE},
        WindowsAndMessaging::{GetCursorPos, SetCursorPos},
    },
};

mod capture;
mod placement;
mod topology;

const WORKER: &str = "--local-screen-worker";
#[derive(Debug)]
pub(super) struct Session {
    child: Child,
    finished: Option<mpsc::Receiver<Result<(), String>>>,
    events: mpsc::Receiver<Status>,
    last: std::cell::RefCell<Status>,
}

impl Session {
    pub(super) fn start(
        side: Side,
        report: impl Fn(&'static str) + Send + 'static,
    ) -> Result<Self, String> {
        Self::spawn(
            side,
            &std::env::current_exe().map_err(|e| e.to_string())?,
            report,
        )
    }

    fn spawn(
        side: Side,
        executable: &std::path::Path,
        report: impl Fn(&'static str) + Send + 'static,
    ) -> Result<Self, String> {
        let recover = topology::Layout::backup(side)?;
        let mut child = Command::new(executable)
            .arg(WORKER)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .creation_flags(0x0800_0000)
            .spawn()
            .map_err(|e| format!("启动虚拟屏幕失败（{e}）"))?;
        let (tx, events) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let pipe = child.stdout.take().ok_or("无法读取虚拟屏幕状态")?;
        std::thread::Builder::new()
            .name("screen-status".into())
            .spawn(move || {
                let mut attached = false;
                for message in BufReader::new(pipe).lines().map_while(Result::ok) {
                    match message.as_str() {
                        "attached" => attached = true,
                        "restored" => {
                            attached = false;
                            report("restored");
                        }
                        "ready" => {
                            report("ready");
                            let _ = tx.send(Status::Ready);
                        }
                        "window-on-target" => report("window-on-target"),
                        "window-moved" => report("window-moved"),
                        "window-move-failed" => report("window-move-failed"),
                        _ => {
                            let _ = tx.send(Status::Failed(message));
                        }
                    }
                }
                let result = if attached { recover() } else { Ok(()) };
                if let Err(error) = &result {
                    let _ = tx.send(Status::Failed(error.clone()));
                }
                let _ = done.send(result);
            })
            .map_err(|e| e.to_string())?;
        child
            .stdin
            .as_mut()
            .ok_or("无法连接虚拟屏幕")?
            .write_all(if side == Side::Left { b"L" } else { b"R" })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            child,
            finished: Some(finished),
            events,
            last: std::cell::RefCell::new(Status::Starting),
        })
    }

    pub(super) fn status(&self) -> Status {
        let mut last = self.last.borrow_mut();
        loop {
            match self.events.try_recv() {
                Ok(state) => *last = state,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if !matches!(*last, Status::Failed(_)) {
                        *last = Status::Failed("虚拟屏幕进程已退出，请重新开启".into());
                    }
                    break;
                }
            }
        }
        last.clone()
    }

    pub(super) fn shutdown(&mut self) -> Result<(), String> {
        let Some(finished) = self.finished.take() else {
            return Ok(());
        };
        // Child::wait can already have closed stdin after a crash. The reader
        // still has to complete its fallback before we permit another session.
        drop(self.child.stdin.take());
        finished
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "未能确认显示布局已恢复，请检查 Windows 显示设置。".to_owned())?
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// Must run before the desktop single-instance lock.
pub fn run_screen_worker() -> Option<i32> {
    if std::env::args_os().nth(1)?.to_str()? != WORKER {
        return None;
    }
    let mut command = [0];
    if std::io::stdin().read_exact(&mut command).is_err() {
        return Some(1);
    }
    let side = match command[0] {
        b'L' => Side::Left,
        b'R' => Side::Right,
        _ => return Some(1),
    };
    let (tx, stop) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read(&mut [0]);
        let _ = tx.send(());
    });
    // SAFETY: dedicated helper main thread, all coordinates are physical pixels.
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    match run(side, &stop) {
        Ok(()) => Some(0),
        Err(message) => {
            let _ = writeln!(std::io::stdout(), "{message}");
            Some(1)
        }
    }
}

// A second instance must never borrow a display owned by the first.
fn exclusive_session() -> Result<OwnedHandle, String> {
    use windows_sys::Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
        System::Threading::CreateMutexW,
    };
    // SAFETY: session-local name, non-inheritable handle, no ownership of the mutex itself.
    unsafe {
        let handle = CreateMutexW(
            std::ptr::null(),
            0,
            windows_sys::w!(r"Local\Unbezel.VirtualScreen"),
        );
        if handle.is_null() {
            return Err("无法保留虚拟屏幕，请检查系统权限。".into());
        }
        let already_exists = GetLastError() == ERROR_ALREADY_EXISTS;
        let handle = OwnedHandle::from_raw_handle(handle);
        if already_exists {
            return Err("另一实例正在使用虚拟屏幕。".into());
        }
        Ok(handle)
    }
}

fn run(side: Side, stop: &mpsc::Receiver<()>) -> Result<(), String> {
    let _exclusive = exclusive_session()?;
    let mut layout = topology::Layout::attach(side)?;
    if writeln!(std::io::stdout(), "attached").is_err() {
        return layout.restore();
    }
    let result = mirror(&layout, stop)
        .map_err(|e| format!("虚拟屏幕画面中断（{}），请检查显示设置", e.code()));
    layout.restore()?;
    let _ = writeln!(std::io::stdout(), "restored");
    result
}

fn contains(r: RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

#[derive(Default)]
struct ReturnGesture {
    held: bool,
    first: Option<Instant>,
}

impl ReturnGesture {
    fn update(&mut self, inside: bool, down: bool, now: Instant) -> bool {
        let pressed = down && !self.held;
        self.held = down;
        if !inside {
            self.first = None;
        } else if pressed {
            if self
                .first
                .is_some_and(|t| now.duration_since(t) < Duration::from_millis(550))
            {
                self.first = None;
                return true;
            }
            self.first = Some(now);
        }
        false
    }
}

fn mirror(layout: &topology::Layout, stop: &mpsc::Receiver<()>) -> windows::core::Result<()> {
    let target = layout.target;
    let host = layout.host;
    let _apartment = capture::Apartment::enter()?;
    let mut view =
        capture::View::new(layout, || stop.try_recv() != Err(mpsc::TryRecvError::Empty))?;
    let mut ready = false;
    let mut gesture = ReturnGesture::default();
    let mut placement = placement::Placement::default();
    let started = Instant::now();
    let mut last_check = started;
    let mut pointer = POINT::default();
    let mut stale = None;
    loop {
        if stop.try_recv() != Err(mpsc::TryRecvError::Empty) {
            break;
        }
        if last_check.elapsed() >= Duration::from_millis(500) {
            if !layout.valid() {
                return Err(windows::core::Error::from(windows::core::HRESULT(
                    0x8007_0490_u32.cast_signed(),
                )));
            }
            last_check = Instant::now();
        }
        let frame = view.refresh()?;
        if !ready && frame {
            ready = true;
            if writeln!(std::io::stdout(), "ready").is_err() {
                break;
            }
        }
        if !ready && started.elapsed() > Duration::from_secs(5) {
            return Err(windows::core::Error::from(windows::core::HRESULT(
                0x8007_05B4_u32.cast_signed(),
            )));
        }
        let mut current = POINT::default();
        // SAFETY: only a validated monitor in this session can trigger the overlay.
        unsafe {
            GetCursorPos(&raw mut current)?;
            let down = GetAsyncKeyState(i32::from(VK_ESCAPE.0)) < 0;
            if gesture.update(contains(target, current), down, Instant::now()) {
                current = POINT {
                    x: host.left + (host.right - host.left) / 2,
                    y: host.top + (host.bottom - host.top) / 2,
                };
                SetCursorPos(current.x, current.y)?;
            }
        }
        let inside = contains(target, current);
        if !inside || frame {
            stale = None;
        } else if current != pointer {
            let since = stale.get_or_insert_with(Instant::now);
            if since.elapsed() > Duration::from_secs(3) {
                return Err(windows::core::Error::from(windows::core::HRESULT(
                    0x8007_05B4_u32.cast_signed(),
                )));
            }
        }
        pointer = current;
        view.visible(ready && inside)?;
        if let Some(event) = placement.update(ready && inside, target) {
            let _ = writeln!(std::io::stdout(), "{event}");
        }
        if stop.recv_timeout(Duration::from_millis(if inside { 4 } else { 10 }))
            != Err(mpsc::RecvTimeoutError::Timeout)
        {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_requires_two_presses_during_one_visit() {
        let mut gesture = ReturnGesture::default();
        let now = Instant::now();
        let mut update =
            |inside, down, ms| gesture.update(inside, down, now + Duration::from_millis(ms));
        assert!(!update(true, true, 0));
        assert!(!update(true, true, 100));
        assert!(!update(false, false, 120));
        assert!(!update(true, true, 160));
        assert!(!update(true, false, 200));
        assert!(!update(true, true, 850));
        assert!(!update(true, false, 870));
        assert!(update(true, true, 990));
        assert!(!update(true, true, 1000));
    }
}
