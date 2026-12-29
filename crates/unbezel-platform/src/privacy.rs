//! Remote display wake, screen lock, and controlled-side privacy curtain primitives.
//!
//! All OS-specific `unsafe` FFI lives inside `mac` and `win`; this module is 100% safe Rust.

use std::{
    fmt,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicU64;

/// Default local escape hint displayed on the controlled machine's physical privacy curtain.
pub const PRIVACY_CURTAIN_HINT: &str = "Unbezel 远程控制中 · 连续按 Esc × 3 退出隐私模式";

/// Default window within which three consecutive physical `Esc` presses dismiss the curtain.
pub const DEFAULT_TRIPLE_ESC_WINDOW: Duration = Duration::from_millis(1200);

/// Minimum Windows OS build number required for `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`.
///
/// Windows 10 Version 2004 (Build 19041) introduced `WDA_EXCLUDEFROMCAPTURE`. On earlier builds,
/// `SetWindowDisplayAffinity` can return non-zero while silently degrading to `WDA_MONITOR`,
/// rendering a solid black rectangle into screen captures and blinding remote control.
pub const WIN10_2004_MIN_BUILD: u32 = 19_041;

/// Returns `true` when a Windows kernel `(major, build)` version supports `WDA_EXCLUDEFROMCAPTURE`.
pub const fn windows_supports_exclude_from_capture(major: u32, build: u32) -> bool {
    major > 10 || (major == 10 && build >= WIN10_2004_MIN_BUILD)
}

/// Wakes a sleeping display so lock-screen streaming works without injecting destructive keystrokes.
///
/// - **macOS**: Declares local user activity via `IOKit` `IOPMAssertionDeclareUserActivity`
///   (`kIOPMUserActiveLocal`) and, if the main display still reports asleep, emits a zero-delta
///   pointer pulse at the current cursor location.
/// - **Windows**: Pulses `SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)`
///   (without `ES_CONTINUOUS`, so normal sleep timers remain intact) followed by a zero-delta
///   `MOUSEEVENTF_MOVE` `SendInput` wake pulse.
pub fn wake_display() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        crate::mac::workspace::wake_display()
    }
    #[cfg(target_os = "windows")]
    {
        crate::win::workspace::wake_display()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Err("wake_display is only supported on macOS and Windows".to_owned())
    }
}

/// Immediately locks the local desktop session (used for controlled-side lock-on-disconnect).
///
/// - **macOS**: Invokes `SACLockScreenImmediate` from `login.framework` via dynamic lookup,
///   falling back to `CGSession -suspend` and finally `pmset displaysleepnow`.
/// - **Windows**: Invokes Win32 `LockWorkStation`.
pub fn lock_screen() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        crate::mac::workspace::lock_screen()
    }
    #[cfg(target_os = "windows")]
    {
        crate::win::workspace::lock_screen()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Err("lock_screen is only supported on macOS and Windows".to_owned())
    }
}

/// Pure, deterministic tracker for the physical `Esc × 3` emergency curtain escape gesture.
///
/// Only non-injected local physical `Escape` key-down events should be fed into [`Self::record_press`]
/// so remote `Esc` presses sent by the controller cannot accidentally dismiss the curtain.
#[derive(Debug, Clone)]
pub struct TripleEscTracker {
    window: Duration,
    stamps: [Option<Instant>; 3],
    len: usize,
}

impl Default for TripleEscTracker {
    fn default() -> Self {
        Self::new(DEFAULT_TRIPLE_ESC_WINDOW)
    }
}

impl TripleEscTracker {
    /// Creates a tracker requiring 3 presses within `window`.
    pub const fn new(window: Duration) -> Self {
        Self {
            window,
            stamps: [None, None, None],
            len: 0,
        }
    }

    /// Resets any partial escape press history.
    pub const fn reset(&mut self) {
        self.stamps = [None, None, None];
        self.len = 0;
    }

    /// Records a local physical `Esc` key-down at `now`.
    ///
    /// Returns `true` when this press completes 3 presses within [`Self::window`] (and resets
    /// internal state so subsequent sequences start cleanly).
    pub fn record_press(&mut self, now: Instant) -> bool {
        // Drop timestamps older than `window` while keeping chronological order.
        let mut kept = [None; 3];
        let mut kept_len = 0usize;
        for stamp in self.stamps.into_iter().take(self.len).flatten() {
            if now.saturating_duration_since(stamp) <= self.window {
                kept[kept_len] = Some(stamp);
                kept_len += 1;
            }
        }
        if kept_len >= 2 {
            // Two valid prior presses + current press = 3 presses within `window`.
            self.reset();
            return true;
        }
        kept[kept_len] = Some(now);
        self.stamps = kept;
        self.len = kept_len + 1;
        false
    }
}

/// Callback invoked if the local physical user triggers `Esc × 3` to exit privacy mode early.
pub type PrivacyEscapeCallback = Arc<dyn Fn() + Send + Sync>;

/// Configuration for [`PrivacyCurtainGuard`].
#[derive(Clone)]
pub struct PrivacyCurtainConfig {
    /// Hint text rendered at the center of the local dark overlay.
    pub hint_text: String,
    /// Optional callback invoked when the local user dismisses the curtain via `Esc × 3`.
    pub on_local_escape: Option<PrivacyEscapeCallback>,
    /// Whether to automatically lock the local screen when the guard is torn down
    /// (unless dismissed early by the local physical user via `Esc × 3`).
    pub lock_on_drop: bool,
}

impl fmt::Debug for PrivacyCurtainConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivacyCurtainConfig")
            .field("hint_text", &self.hint_text)
            .field("has_on_local_escape", &self.on_local_escape.is_some())
            .field("lock_on_drop", &self.lock_on_drop)
            .finish()
    }
}

impl Default for PrivacyCurtainConfig {
    fn default() -> Self {
        Self {
            hint_text: PRIVACY_CURTAIN_HINT.to_owned(),
            on_local_escape: None,
            lock_on_drop: false,
        }
    }
}

#[derive(Debug)]
enum CurtainBackend {
    #[cfg(target_os = "macos")]
    Mac(crate::mac::workspace::MacPrivacyCurtain),
    #[cfg(target_os = "windows")]
    Win(crate::win::workspace::WinPrivacyCurtain),
    #[cfg(test)]
    Mock(Arc<AtomicBool>),
}

impl CurtainBackend {
    fn teardown(&mut self) {
        #[cfg(not(any(target_os = "macos", target_os = "windows", test)))]
        {
            let _ = self;
        }
        #[cfg(any(target_os = "macos", target_os = "windows", test))]
        match self {
            #[cfg(target_os = "macos")]
            Self::Mac(c) => c.teardown(),
            #[cfg(target_os = "windows")]
            Self::Win(c) => c.teardown(),
            #[cfg(test)]
            Self::Mock(active) => active.store(false, Ordering::Release),
        }
    }
}

/// Process-wide generation counter preventing stale async teardown/setup races on macOS.
#[cfg(target_os = "macos")]
static CURTAIN_GENERATION: AtomicU64 = AtomicU64::new(0);
static ACTIVE_CURTAIN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn active_curtain_mutex() -> &'static Mutex<()> {
    ACTIVE_CURTAIN_LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(target_os = "macos")]
pub(crate) fn next_curtain_generation() -> u64 {
    CURTAIN_GENERATION.fetch_add(1, Ordering::AcqRel) + 1
}

/// RAII guard for the controlled-side physical privacy curtain.
///
/// While active, physical onlookers at the controlled machine see an opaque obsidian privacy
/// overlay displaying `"Unbezel 远程控制中 · 连续按 Esc × 3 退出隐私模式"` while screen capture
/// (`ScreenCaptureKit` on macOS via `NSWindowSharingNone` + `SCContentFilter` exclusion; DXGI /
/// GDI on Windows via `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`) continues capturing
/// the real desktop underneath and remote pointer clicks pass straight through.
///
/// Dropping this guard—whether on normal disconnect or during stack unwinding from a panic—
/// unconditionally tears down the overlay so the physical user can never be locked out of
/// their screen.
#[derive(Debug)]
pub struct PrivacyCurtainGuard {
    backend: Option<CurtainBackend>,
    escaped_by_user: Arc<AtomicBool>,
    lock_on_drop: bool,
    active: bool,
}

impl PrivacyCurtainGuard {
    /// Enables the controlled-side privacy curtain with default settings (`PRIVACY_CURTAIN_HINT`,
    /// `lock_on_drop = false`).
    pub fn enable() -> Result<Self, String> {
        Self::enable_with_config(PrivacyCurtainConfig::default())
    }

    /// Enables the controlled-side privacy curtain with custom hint text, local-escape callback,
    /// and optional lock-on-drop behavior.
    pub fn enable_with_config(config: PrivacyCurtainConfig) -> Result<Self, String> {
        let _guard = active_curtain_mutex()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let escaped_by_user = Arc::new(AtomicBool::new(false));
        let escaped_clone = Arc::clone(&escaped_by_user);
        let user_cb = config.on_local_escape;
        let on_escape: PrivacyEscapeCallback = Arc::new(move || {
            if !escaped_clone.swap(true, Ordering::AcqRel)
                && let Some(cb) = user_cb.as_ref()
            {
                cb();
            }
        });

        let hint = if config.hint_text.trim().is_empty() {
            PRIVACY_CURTAIN_HINT.to_owned()
        } else {
            config.hint_text
        };

        #[cfg(target_os = "macos")]
        let backend = {
            let mac_curtain = crate::mac::workspace::MacPrivacyCurtain::enable(&hint, on_escape)?;
            CurtainBackend::Mac(mac_curtain)
        };
        #[cfg(target_os = "windows")]
        let backend = {
            let win_curtain = crate::win::workspace::WinPrivacyCurtain::enable(&hint, on_escape)?;
            CurtainBackend::Win(win_curtain)
        };
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (hint, on_escape);
            return Err("privacy curtain is only supported on macOS and Windows".to_owned());
        }

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        Ok(Self {
            backend: Some(backend),
            escaped_by_user,
            lock_on_drop: config.lock_on_drop,
            active: true,
        })
    }

    #[cfg(test)]
    fn from_mock(active_flag: Arc<AtomicBool>, lock_on_drop: bool) -> Self {
        active_flag.store(true, Ordering::Release);
        Self {
            backend: Some(CurtainBackend::Mock(active_flag)),
            escaped_by_user: Arc::new(AtomicBool::new(false)),
            lock_on_drop,
            active: true,
        }
    }

    /// Returns `true` if the curtain has not been torn down and was not escaped by the local user.
    pub fn is_active(&self) -> bool {
        self.active && !self.escaped_by_user.load(Ordering::Acquire)
    }

    /// Returns `true` if the physical local user dismissed the curtain via `Esc × 3`.
    pub fn was_escaped_by_user(&self) -> bool {
        self.escaped_by_user.load(Ordering::Acquire)
    }

    /// Explicitly disables and tears down the privacy curtain (consumes the guard).
    pub fn disable(mut self) {
        self.teardown_inner();
    }

    /// Explicitly disables the privacy curtain without triggering `lock_on_drop`.
    pub fn disable_without_lock(mut self) {
        self.lock_on_drop = false;
        self.teardown_inner();
    }

    fn teardown_inner(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let backend = {
            let _lock_guard = active_curtain_mutex()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.backend.take()
        };
        // CRITICAL: Never hold `active_curtain_mutex` across `backend.teardown()` (which joins
        // the Win32 curtain pump thread), so an `Esc×3` callback or overlapping enable/teardown
        // can never deadlock.
        if let Some(mut backend) = backend {
            backend.teardown();
        }

        if self.lock_on_drop && !self.escaped_by_user.load(Ordering::Acquire) {
            let _ = lock_screen();
        }
    }
}

impl Drop for PrivacyCurtainGuard {
    fn drop(&mut self) {
        self.teardown_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triple_esc_tracker_triggers_only_within_window() {
        let mut tracker = TripleEscTracker::new(Duration::from_millis(1200));
        let t0 = Instant::now();
        assert!(!tracker.record_press(t0));
        assert!(!tracker.record_press(t0 + Duration::from_millis(300)));
        assert!(tracker.record_press(t0 + Duration::from_millis(900)));

        // After triggering, state resets cleanly so a single extra Esc does not re-trigger.
        assert!(!tracker.record_press(t0 + Duration::from_millis(950)));

        // Presses spread wider than the window do not trigger.
        let mut slow = TripleEscTracker::new(Duration::from_millis(500));
        assert!(!slow.record_press(t0));
        assert!(!slow.record_press(t0 + Duration::from_millis(400)));
        assert!(!slow.record_press(t0 + Duration::from_millis(800)));
        // A quick third press within 500ms of the second + third does trigger.
        assert!(slow.record_press(t0 + Duration::from_millis(850)));
    }

    #[test]
    fn windows_exclude_from_capture_requires_win10_2004_or_newer() {
        assert!(!windows_supports_exclude_from_capture(6, 7601));
        assert!(!windows_supports_exclude_from_capture(6, 9600));
        assert!(!windows_supports_exclude_from_capture(10, 17_763));
        assert!(!windows_supports_exclude_from_capture(10, 18_363));
        assert!(!windows_supports_exclude_from_capture(10, 19_040));
        assert!(windows_supports_exclude_from_capture(10, WIN10_2004_MIN_BUILD));
        assert!(windows_supports_exclude_from_capture(10, 22_631));
        assert!(windows_supports_exclude_from_capture(11, 0));
    }

    #[test]
    fn privacy_curtain_guard_tears_down_on_drop_and_panic() {
        let active = Arc::new(AtomicBool::new(false));
        {
            let guard = PrivacyCurtainGuard::from_mock(Arc::clone(&active), false);
            assert!(guard.is_active());
            assert!(active.load(Ordering::Acquire));
        }
        assert!(
            !active.load(Ordering::Acquire),
            "RAII drop must always tear down privacy curtain"
        );

        // Verify unwind safety on panic so user is never locked out of physical screen.
        let panic_active = Arc::new(AtomicBool::new(false));
        let flag_ref = Arc::clone(&panic_active);
        let res = std::panic::catch_unwind(move || {
            let _guard = PrivacyCurtainGuard::from_mock(flag_ref, false);
            panic!("simulated disconnect panic");
        });
        assert!(res.is_err());
        assert!(
            !panic_active.load(Ordering::Acquire),
            "panic unwinding must still tear down privacy curtain"
        );
    }

    #[test]
    fn wake_display_succeeds_safely_without_panicking() {
        #[cfg(target_os = "macos")]
        {
            let res = wake_display();
            assert!(
                res.is_ok(),
                "IOPMAssertionDeclareUserActivity should succeed on macOS: {res:?}"
            );
        }
    }
}
