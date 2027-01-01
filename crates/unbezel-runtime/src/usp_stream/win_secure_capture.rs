//! Seamless Windows Secure Desktop (`WinSta0\Winlogon` / UAC / Lock Screen) capture fallback.
//!
//! When `unbezel-app.exe` runs at Medium Integrity Level (preserving Windows Explorer drag-and-drop),
//! `IDXGIOutput1::DuplicateOutput` fails with `E_ACCESSDENIED (0x80070005)` whenever Windows enters
//! `WinSta0\Winlogon` (Lock Screen password prompt, `LogonUI.exe`, or UAC Secure Desktop).
//!
//! [`SecureDesktopFallbackCapture`] wraps the primary zero-copy DXGI capture source and:
//! 1. Keeps 100% zero-copy GPU DXGI capture untouched on the normal `WinSta0\Default` desktop.
//! 2. Automatically falls back to the `LocalSystem` Session-N capture pipe
//!    (`ElevatedCaptureSession`) whenever DXGI is denied at startup (`0x80070005`) or stalls on a
//!    Secure Desktop switch mid-stream.
//! 3. Periodically probes DXGI reattachment once the active input desktop returns to
//!    `WinSta0\Default` and seamlessly switches back to zero-copy GPU capture without dropping the
//!    USP stream or breaking monotonic `frame_id` ordering.

use std::fmt;
use std::time::{Duration, Instant};

use unbezel_stream_hw::{CapturedFrame, HwError, HwResult, VideoCaptureSource};

/// Win32 `E_ACCESSDENIED` (`0x80070005` as signed `HRESULT`).
pub(super) const WIN_E_ACCESSDENIED: i32 = -2_147_024_891_i32;

const DEFAULT_FALLBACK_FRAME_INTERVAL: Duration = Duration::from_millis(33);
const DEFAULT_DXGI_PROBE_INTERVAL: Duration = Duration::from_millis(500);
const DEFAULT_TRANSITION_GRACE: Duration = Duration::from_millis(180);
const DEFAULT_MAX_CONSECUTIVE_FALLBACK_ERRORS: u32 = 60;

/// Returns `true` when `err` indicates Win32 `E_ACCESSDENIED (0x80070005)` from DXGI Desktop
/// Duplication (typically triggered by `WinSta0\Winlogon` Lock Screen or UAC Secure Desktop).
pub(super) fn is_win_secure_desktop_access_denied(err: &HwError) -> bool {
    match err {
        HwError::Backend { code, message } => {
            *code == WIN_E_ACCESSDENIED
                || message.contains("0x80070005")
                || message.contains("E_ACCESSDENIED")
        }
        HwError::Capture(message) => {
            message.contains("0x80070005") || message.contains("E_ACCESSDENIED")
        }
        _ => false,
    }
}

/// Returns `true` when a `WinDxgiCaptureSource` timeout indicates an active desktop/UAC/Lock Screen
/// transition waiting to reattach DXGI duplication.
pub(super) fn is_dxgi_desktop_transition_timeout(msg: &str) -> bool {
    msg.contains("UAC/Lock Screen")
        || msg.contains("after desktop/mode switch")
        || msg.contains("waiting for active desktop")
}

/// Pluggable backend for `LocalSystem` Secure Desktop frame capture (mocked cleanly in unit tests).
pub(super) trait SecureDesktopFallbackBackend: Send + fmt::Debug {
    fn is_secure_desktop_active(&self) -> bool;
    fn capture_frame(&mut self, display_index: u32, max_width: u32) -> HwResult<CapturedFrame>;
    fn disconnect(&mut self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureActiveMode {
    Stopped,
    Primary,
    ElevatedFallback,
}

/// Hybrid capture wrapper pairing a primary zero-copy DXGI source with automatic `LocalSystem`
/// Secure Desktop fallback and seamless DXGI recovery once the user unlocks Windows.
pub(super) struct SecureDesktopFallbackCapture<B: SecureDesktopFallbackBackend> {
    primary: Box<dyn VideoCaptureSource>,
    backend: B,
    display_index: u32,
    max_width: u32,
    fallback_frame_interval: Duration,
    dxgi_probe_interval: Duration,
    transition_grace: Duration,
    max_consecutive_fallback_errors: u32,
    mode: CaptureActiveMode,
    transition_started_at: Option<Instant>,
    last_fallback_frame_at: Option<Instant>,
    last_dxgi_probe_at: Option<Instant>,
    prefetched_frame: Option<CapturedFrame>,
    consecutive_fallback_errors: u32,
    next_frame_id: u64,
}

impl<B: SecureDesktopFallbackBackend> fmt::Debug for SecureDesktopFallbackCapture<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecureDesktopFallbackCapture")
            .field("display_index", &self.display_index)
            .field("max_width", &self.max_width)
            .field("mode", &self.mode)
            .field("next_frame_id", &self.next_frame_id)
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

impl<B: SecureDesktopFallbackBackend> SecureDesktopFallbackCapture<B> {
    pub(super) fn new(
        primary: Box<dyn VideoCaptureSource>,
        backend: B,
        display_index: u32,
        max_width: u32,
    ) -> Self {
        Self {
            primary,
            backend,
            display_index,
            max_width,
            fallback_frame_interval: DEFAULT_FALLBACK_FRAME_INTERVAL,
            dxgi_probe_interval: DEFAULT_DXGI_PROBE_INTERVAL,
            transition_grace: DEFAULT_TRANSITION_GRACE,
            max_consecutive_fallback_errors: DEFAULT_MAX_CONSECUTIVE_FALLBACK_ERRORS,
            mode: CaptureActiveMode::Stopped,
            transition_started_at: None,
            last_fallback_frame_at: None,
            last_dxgi_probe_at: None,
            prefetched_frame: None,
            consecutive_fallback_errors: 0,
            next_frame_id: 0,
        }
    }

    fn take_frame_id(&mut self) -> u64 {
        let id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.saturating_add(1);
        id
    }

    fn enter_elevated_fallback(
        &mut self,
        first_frame: CapturedFrame,
        prefetch: bool,
    ) -> CapturedFrame {
        let _ = self.primary.stop();
        self.mode = CaptureActiveMode::ElevatedFallback;
        self.transition_started_at = None;
        self.consecutive_fallback_errors = 0;
        self.last_dxgi_probe_at = Some(Instant::now());
        if prefetch {
            self.last_fallback_frame_at = None;
            first_frame
        } else {
            self.last_fallback_frame_at = Some(Instant::now());
            let mut frame = first_frame;
            frame.frame_id = self.take_frame_id();
            frame
        }
    }

    fn format_secure_desktop_blocked_error(dxgi_err: &HwError, fallback_err: &HwError) -> HwError {
        let detail = match fallback_err {
            HwError::Capture(msg)
            | HwError::PermissionDenied(msg)
            | HwError::Backend { message: msg, .. } => msg.as_str(),
            _ => "",
        };
        if detail.contains("系统权限") || detail.contains("更新服务") || detail.contains("系统服务")
        {
            HwError::Capture(format!("secure_desktop_blocked: {detail}"))
        } else {
            HwError::Capture(format!(
                "secure_desktop_blocked: 远端 Windows 正处于锁屏/登录安全桌面，需在远端「系统权限」安装或更新系统服务才能查看画面并输入密码（{dxgi_err}；{fallback_err}）"
            ))
        }
    }

    fn next_frame_primary(&mut self, timeout: Duration) -> HwResult<CapturedFrame> {
        match self.primary.next_frame(timeout) {
            Ok(mut frame) => {
                self.transition_started_at = None;
                frame.frame_id = self.take_frame_id();
                Ok(frame)
            }
            Err(HwError::Timeout(msg)) if is_dxgi_desktop_transition_timeout(&msg) => {
                let started = *self.transition_started_at.get_or_insert_with(Instant::now);
                if (self.backend.is_secure_desktop_active()
                    || started.elapsed() >= self.transition_grace)
                    && let Ok(frame) = self
                        .backend
                        .capture_frame(self.display_index, self.max_width)
                {
                    return Ok(self.enter_elevated_fallback(frame, false));
                }
                Err(HwError::Timeout(msg))
            }
            Err(other) => {
                if (is_win_secure_desktop_access_denied(&other)
                    || self.backend.is_secure_desktop_active())
                    && let Ok(frame) = self
                        .backend
                        .capture_frame(self.display_index, self.max_width)
                {
                    return Ok(self.enter_elevated_fallback(frame, false));
                }
                Err(other)
            }
        }
    }

    fn next_frame_elevated(&mut self, timeout: Duration) -> HwResult<CapturedFrame> {
        if let Some(mut frame) = self.prefetched_frame.take() {
            self.last_fallback_frame_at = Some(Instant::now());
            self.consecutive_fallback_errors = 0;
            frame.frame_id = self.take_frame_id();
            return Ok(frame);
        }

        // Periodically try reattaching zero-copy DXGI once Windows leaves the Secure Desktop.
        if self
            .last_dxgi_probe_at
            .is_none_or(|t| t.elapsed() >= self.dxgi_probe_interval)
        {
            self.last_dxgi_probe_at = Some(Instant::now());
            if !self.backend.is_secure_desktop_active() && self.primary.start().is_ok() {
                self.backend.disconnect();
                self.mode = CaptureActiveMode::Primary;
                self.transition_started_at = None;
                self.consecutive_fallback_errors = 0;
                return self.next_frame_primary(timeout);
            }
        }

        if let Some(last) = self.last_fallback_frame_at
            && let Some(rem) = self.fallback_frame_interval.checked_sub(last.elapsed())
        {
            let wait = rem.min(timeout);
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }

        match self
            .backend
            .capture_frame(self.display_index, self.max_width)
        {
            Ok(mut frame) => {
                self.consecutive_fallback_errors = 0;
                self.last_fallback_frame_at = Some(Instant::now());
                frame.frame_id = self.take_frame_id();
                Ok(frame)
            }
            Err(err) => {
                self.consecutive_fallback_errors =
                    self.consecutive_fallback_errors.saturating_add(1);
                if self.consecutive_fallback_errors >= self.max_consecutive_fallback_errors {
                    return Err(err);
                }
                let wait = timeout.min(Duration::from_millis(30));
                if !wait.is_zero() {
                    std::thread::sleep(wait);
                }
                Err(HwError::Timeout(format!(
                    "elevated secure desktop capture retrying: {err}"
                )))
            }
        }
    }
}

impl<B: SecureDesktopFallbackBackend> VideoCaptureSource for SecureDesktopFallbackCapture<B> {
    fn start(&mut self) -> HwResult<()> {
        if self.mode != CaptureActiveMode::Stopped {
            return Ok(());
        }
        match self.primary.start() {
            Ok(()) => {
                self.mode = CaptureActiveMode::Primary;
                self.transition_started_at = None;
                self.consecutive_fallback_errors = 0;
                Ok(())
            }
            Err(dxgi_err) => {
                let secure_desktop = is_win_secure_desktop_access_denied(&dxgi_err)
                    || self.backend.is_secure_desktop_active();
                if !secure_desktop {
                    return Err(dxgi_err);
                }
                match self
                    .backend
                    .capture_frame(self.display_index, self.max_width)
                {
                    Ok(frame) => {
                        let stashed = self.enter_elevated_fallback(frame, true);
                        self.prefetched_frame = Some(stashed);
                        Ok(())
                    }
                    Err(fallback_err) => Err(Self::format_secure_desktop_blocked_error(
                        &dxgi_err,
                        &fallback_err,
                    )),
                }
            }
        }
    }

    fn stop(&mut self) -> HwResult<()> {
        let _ = self.primary.stop();
        self.backend.disconnect();
        self.mode = CaptureActiveMode::Stopped;
        self.transition_started_at = None;
        self.last_fallback_frame_at = None;
        self.last_dxgi_probe_at = None;
        self.prefetched_frame = None;
        self.consecutive_fallback_errors = 0;
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> HwResult<CapturedFrame> {
        match self.mode {
            CaptureActiveMode::Stopped => Err(HwError::Capture(
                "SecureDesktopFallbackCapture is not started".to_owned(),
            )),
            CaptureActiveMode::Primary => self.next_frame_primary(timeout),
            CaptureActiveMode::ElevatedFallback => self.next_frame_elevated(timeout),
        }
    }

    fn is_running(&self) -> bool {
        self.mode != CaptureActiveMode::Stopped
    }

    fn drain_audio_pcm(&mut self, out: &mut Vec<i16>) -> usize {
        if self.mode == CaptureActiveMode::Primary {
            self.primary.drain_audio_pcm(out)
        } else {
            0
        }
    }
}

#[cfg(target_os = "windows")]
mod win_backend {
    use std::sync::Arc;
    use std::time::Duration;

    use unbezel_platform::win::{ElevatedCaptureSession, is_active_input_desktop_inaccessible};
    use unbezel_stream_hw::{
        CapturedFrame, CpuFrameSurface, HwError, HwResult, PixelFormat, VideoCaptureSource,
        monotonic_now_us,
    };

    use super::{SecureDesktopFallbackBackend, SecureDesktopFallbackCapture};

    #[derive(Debug, Default)]
    struct WinElevatedCaptureBackend {
        session: Option<ElevatedCaptureSession>,
    }

    impl WinElevatedCaptureBackend {
        fn capture_once(
            &mut self,
            display_index: u32,
            max_width: u32,
        ) -> Result<
            unbezel_platform::win_elevated::ElevatedCapturedFrame,
            unbezel_platform::PlatformError,
        > {
            if self.session.is_none() {
                self.session = Some(ElevatedCaptureSession::connect(Duration::from_millis(400))?);
            }
            let res = self
                .session
                .as_mut()
                .expect("connected above")
                .capture_display_bgra(display_index, max_width);
            if res.is_ok() {
                return res;
            }
            // Drop stale pipe and retry once in case the service agent recycled cleanly.
            self.session = None;
            let mut fresh = ElevatedCaptureSession::connect(Duration::from_millis(250))?;
            let retry = fresh.capture_display_bgra(display_index, max_width)?;
            self.session = Some(fresh);
            Ok(retry)
        }
    }

    impl SecureDesktopFallbackBackend for WinElevatedCaptureBackend {
        fn is_secure_desktop_active(&self) -> bool {
            is_active_input_desktop_inaccessible()
        }

        fn capture_frame(&mut self, display_index: u32, max_width: u32) -> HwResult<CapturedFrame> {
            let captured = self
                .capture_once(display_index, max_width)
                .map_err(|e| HwError::Capture(e.to_string()))?;
            let surface = Arc::new(CpuFrameSurface::from_bgra(
                captured.width,
                captured.height,
                captured.bgra,
            )?);
            Ok(CapturedFrame {
                frame_id: 0,
                capture_ts_us: monotonic_now_us(),
                width: captured.width,
                height: captured.height,
                pixel_format: PixelFormat::Bgra8,
                dirty_rects: Vec::new(),
                move_rects: Vec::new(),
                surface,
                is_idle: false,
            })
        }

        fn disconnect(&mut self) {
            self.session = None;
        }
    }

    /// Wraps Windows DXGI capture with seamless `LocalSystem` Secure Desktop (`Winlogon` / UAC)
    /// fallback and automatic zero-copy DXGI recovery.
    pub(crate) fn wrap_windows_capture(
        primary: Box<dyn VideoCaptureSource>,
        display_index: u32,
        max_width: u32,
    ) -> Box<dyn VideoCaptureSource> {
        Box::new(SecureDesktopFallbackCapture::new(
            primary,
            WinElevatedCaptureBackend::default(),
            display_index,
            max_width,
        ))
    }
}

#[cfg(target_os = "windows")]
pub(super) use win_backend::wrap_windows_capture;

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use unbezel_stream_hw::{CpuFrameSurface, PixelFormat, monotonic_now_us};

    use super::*;

    fn make_frame(w: u32, h: u32, tag_blue: u8) -> CapturedFrame {
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        for px in bgra.as_chunks_mut::<4>().0 {
            px[0] = tag_blue;
            px[1] = 0x20;
            px[2] = 0x30;
            px[3] = 0xFF;
        }
        CapturedFrame {
            frame_id: 0,
            capture_ts_us: monotonic_now_us(),
            width: w,
            height: h,
            pixel_format: PixelFormat::Bgra8,
            dirty_rects: Vec::new(),
            move_rects: Vec::new(),
            surface: Arc::new(CpuFrameSurface::from_bgra(w, h, bgra).unwrap()),
            is_idle: false,
        }
    }

    #[derive(Debug)]
    struct MockPrimarySource {
        start_results: VecDeque<HwResult<()>>,
        next_results: VecDeque<HwResult<CapturedFrame>>,
        running: bool,
        start_calls: u32,
    }

    impl MockPrimarySource {
        fn new(
            start_results: impl IntoIterator<Item = HwResult<()>>,
            next_results: impl IntoIterator<Item = HwResult<CapturedFrame>>,
        ) -> Self {
            Self {
                start_results: start_results.into_iter().collect(),
                next_results: next_results.into_iter().collect(),
                running: false,
                start_calls: 0,
            }
        }
    }

    impl VideoCaptureSource for MockPrimarySource {
        fn start(&mut self) -> HwResult<()> {
            self.start_calls += 1;
            let res = self.start_results.pop_front().unwrap_or(Ok(()));
            if res.is_ok() {
                self.running = true;
            }
            res
        }

        fn stop(&mut self) -> HwResult<()> {
            self.running = false;
            Ok(())
        }

        fn next_frame(&mut self, _timeout: Duration) -> HwResult<CapturedFrame> {
            self.next_results
                .pop_front()
                .unwrap_or_else(|| Ok(make_frame(16, 16, 0x11)))
        }

        fn is_running(&self) -> bool {
            self.running
        }
    }

    #[derive(Debug)]
    struct MockElevatedBackend {
        secure_active: Arc<AtomicBool>,
        captures: Arc<AtomicU32>,
        disconnects: Arc<AtomicU32>,
        fail_capture: Arc<AtomicBool>,
    }

    impl MockElevatedBackend {
        fn new(
            secure_active: bool,
        ) -> (
            Self,
            Arc<AtomicBool>,
            Arc<AtomicU32>,
            Arc<AtomicU32>,
            Arc<AtomicBool>,
        ) {
            let sec = Arc::new(AtomicBool::new(secure_active));
            let caps = Arc::new(AtomicU32::new(0));
            let discs = Arc::new(AtomicU32::new(0));
            let fail = Arc::new(AtomicBool::new(false));
            (
                Self {
                    secure_active: Arc::clone(&sec),
                    captures: Arc::clone(&caps),
                    disconnects: Arc::clone(&discs),
                    fail_capture: Arc::clone(&fail),
                },
                sec,
                caps,
                discs,
                fail,
            )
        }
    }

    impl SecureDesktopFallbackBackend for MockElevatedBackend {
        fn is_secure_desktop_active(&self) -> bool {
            self.secure_active.load(Ordering::Acquire)
        }

        fn capture_frame(
            &mut self,
            _display_index: u32,
            _max_width: u32,
        ) -> HwResult<CapturedFrame> {
            if self.fail_capture.load(Ordering::Acquire) {
                return Err(HwError::Capture(
                    "远端 Windows 正处于锁屏/登录安全桌面，需在远端「系统权限」安装 Unbezel 系统服务"
                        .to_owned(),
                ));
            }
            self.captures.fetch_add(1, Ordering::AcqRel);
            Ok(make_frame(16, 16, 0xEE))
        }

        fn disconnect(&mut self) {
            self.disconnects.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn start_on_winlogon_access_denied_falls_back_and_recovers_to_dxgi() {
        let primary = MockPrimarySource::new(
            [
                Err(HwError::Backend {
                    code: WIN_E_ACCESSDENIED,
                    message: "IDXGIOutput1::DuplicateOutput failed: 拒绝访问。 (0x80070005)"
                        .to_owned(),
                }),
                Ok(()),
            ],
            [Ok(make_frame(16, 16, 0x22))],
        );
        let (backend, secure_active, captures, disconnects, _fail) = MockElevatedBackend::new(true);
        let mut cap = SecureDesktopFallbackCapture::new(Box::new(primary), backend, 0, 2560);
        cap.fallback_frame_interval = Duration::ZERO;
        cap.dxgi_probe_interval = Duration::ZERO;

        cap.start()
            .expect("fallback must allow stream start on Winlogon");
        assert!(cap.is_running());
        assert_eq!(cap.mode, CaptureActiveMode::ElevatedFallback);
        assert_eq!(captures.load(Ordering::Acquire), 1);

        // First frame returns the prefetched Winlogon frame immediately with frame_id=0.
        let f0 = cap.next_frame(Duration::from_millis(5)).unwrap();
        assert_eq!(f0.frame_id, 0);
        assert_eq!(f0.surface.read_bgra().unwrap()[0], 0xEE);
        assert_eq!(captures.load(Ordering::Acquire), 1);

        // Second frame while still on Winlogon pulls live elevated frame with frame_id=1.
        let f1 = cap.next_frame(Duration::from_millis(5)).unwrap();
        assert_eq!(f1.frame_id, 1);
        assert_eq!(f1.surface.read_bgra().unwrap()[0], 0xEE);
        assert_eq!(captures.load(Ordering::Acquire), 2);

        // User unlocks Windows -> Secure Desktop clears -> automatically recovers back to DXGI!
        secure_active.store(false, Ordering::Release);
        let f2 = cap.next_frame(Duration::from_millis(5)).unwrap();
        assert_eq!(cap.mode, CaptureActiveMode::Primary);
        assert_eq!(
            f2.frame_id, 2,
            "frame_id must remain strictly monotonic across recovery"
        );
        assert_eq!(f2.surface.read_bgra().unwrap()[0], 0x22);
        assert_eq!(disconnects.load(Ordering::Acquire), 1);
    }

    #[test]
    fn mid_stream_lock_screen_transition_switches_to_elevated_without_dropping_stream() {
        let primary = MockPrimarySource::new(
            [Ok(())],
            [
                Ok(make_frame(16, 16, 0x33)),
                Err(HwError::Timeout(
                    "DXGI waiting for active desktop after UAC/Lock Screen switch".to_owned(),
                )),
            ],
        );
        let (backend, secure_active, captures, _disconnects, _fail) =
            MockElevatedBackend::new(false);
        let mut cap = SecureDesktopFallbackCapture::new(Box::new(primary), backend, 0, 2560);
        cap.fallback_frame_interval = Duration::ZERO;

        cap.start().unwrap();
        let f0 = cap.next_frame(Duration::from_millis(5)).unwrap();
        assert_eq!(f0.frame_id, 0);
        assert_eq!(f0.surface.read_bgra().unwrap()[0], 0x33);

        // User locks screen mid-stream -> Winlogon becomes active -> immediate switch to elevated!
        secure_active.store(true, Ordering::Release);
        let f1 = cap.next_frame(Duration::from_millis(5)).unwrap();
        assert_eq!(cap.mode, CaptureActiveMode::ElevatedFallback);
        assert_eq!(f1.frame_id, 1);
        assert_eq!(f1.surface.read_bgra().unwrap()[0], 0xEE);
        assert_eq!(captures.load(Ordering::Acquire), 1);
    }

    #[test]
    fn start_on_winlogon_without_service_returns_actionable_secure_desktop_error() {
        let primary = MockPrimarySource::new(
            [Err(HwError::Backend {
                code: WIN_E_ACCESSDENIED,
                message: "IDXGIOutput1::DuplicateOutput failed: 拒绝访问。 (0x80070005)".to_owned(),
            })],
            [],
        );
        let (backend, _sec, _caps, _discs, fail) = MockElevatedBackend::new(true);
        fail.store(true, Ordering::Release);
        let mut cap = SecureDesktopFallbackCapture::new(Box::new(primary), backend, 0, 2560);

        let err = cap
            .start()
            .expect_err("must fail when elevated service is unavailable");
        let msg = err.to_string();
        assert!(msg.contains("secure_desktop_blocked:"), "got {msg}");
        assert!(msg.contains("系统权限"), "got {msg}");
    }
}
