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

/// Returns `true` when a Windows `GUID_CONSOLE_DISPLAY_STATE` payload indicates display off.
///
/// Windows defines `0 = Off`, `1 = On`, `2 = Dimmed` (still rendering/awake). Unknown values are
/// treated conservatively as awake so a future OS state never falsely blocks edge crossing.
#[must_use]
pub const fn windows_console_display_state_is_asleep(state: u32) -> bool {
    state == 0
}

/// Returns `true` when a Windows `GUID_MONITOR_POWER_ON` payload indicates monitor off.
#[must_use]
pub const fn windows_monitor_power_on_is_asleep(state: u32) -> bool {
    state == 0
}

/// Axis-aligned integer pixel rectangle `[left, right) x [top, bottom)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl PixelRect {
    /// Returns the intersection of `self` and `other`, or `None` when empty.
    #[must_use]
    pub const fn intersect(self, other: Self) -> Option<Self> {
        let left = if self.left > other.left {
            self.left
        } else {
            other.left
        };
        let top = if self.top > other.top {
            self.top
        } else {
            other.top
        };
        let right = if self.right < other.right {
            self.right
        } else {
            other.right
        };
        let bottom = if self.bottom < other.bottom {
            self.bottom
        } else {
            other.bottom
        };
        if right <= left || bottom <= top {
            None
        } else {
            Some(Self {
                left,
                top,
                right,
                bottom,
            })
        }
    }
}

/// Computes an adjacent wake-nudge pixel `(nudge_x, nudge_y)` strictly inside the intersection of
/// the cursor's monitor, optional active `GetClipCursor` bounds, and virtual desktop so an atomic
/// absolute round-trip `(nudge -> origin)` never clamps and produces zero net cursor displacement.
///
/// Returns `None` when the cursor is outside the valid region or locked to a `1x1` clip rect.
#[must_use]
pub const fn windows_wake_nudge_target(
    cursor_x: i32,
    cursor_y: i32,
    monitor: PixelRect,
    clip: Option<PixelRect>,
    virtual_desktop: PixelRect,
) -> Option<(i32, i32)> {
    let Some(mut bounds) = monitor.intersect(virtual_desktop) else {
        return None;
    };
    if let Some(clip_rect) = clip {
        let Some(clipped) = bounds.intersect(clip_rect) else {
            return None;
        };
        bounds = clipped;
    }
    if cursor_x < bounds.left
        || cursor_x >= bounds.right
        || cursor_y < bounds.top
        || cursor_y >= bounds.bottom
    {
        return None;
    }
    if cursor_x < bounds.right - 1 {
        Some((cursor_x + 1, cursor_y))
    } else if cursor_x > bounds.left {
        Some((cursor_x - 1, cursor_y))
    } else if cursor_y < bounds.bottom - 1 {
        Some((cursor_x, cursor_y + 1))
    } else if cursor_y > bounds.top {
        Some((cursor_x, cursor_y - 1))
    } else {
        None
    }
}

/// Returns `true` when the Windows display-power monitor should attempt (re-)initialization after
/// an earlier failure once `cooldown` has elapsed.
#[must_use]
pub fn windows_power_monitor_should_retry(
    running_or_starting: bool,
    last_attempt_elapsed: Option<Duration>,
    cooldown: Duration,
) -> bool {
    if running_or_starting {
        return false;
    }
    last_attempt_elapsed.is_none_or(|elapsed| elapsed >= cooldown)
}

/// Outcome of a best-effort [`wake_display_detailed`] request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeDisplayOutcome {
    /// Both the OS power timer/assertion and any required wake input nudge succeeded.
    Woken,
    /// OS power timer (`SetThreadExecutionState`) succeeded, but injecting a cursor wake nudge was
    /// blocked or unconfirmed (e.g. Windows Secure Desktop without a confirmed elevated helper
    /// nudge, or UIPI/session isolation).
    PowerTimerOnly { nudge_error: String },
}

/// Converts a synchronous elevated-helper wake-nudge verification result (`Ok(failed_delta)` or
/// `Err(reason)`) into a [`WakeDisplayOutcome`]. Only `Ok(0)` counts as confirmed [`WakeDisplayOutcome::Woken`].
#[must_use]
pub fn windows_elevated_wake_verify_outcome(
    context: &str,
    verify_result: Result<u64, String>,
) -> WakeDisplayOutcome {
    match verify_result {
        Ok(0) => WakeDisplayOutcome::Woken,
        Ok(failed) => WakeDisplayOutcome::PowerTimerOnly {
            nudge_error: format!(
                "{context}; elevated helper wake nudge failed on active desktop (failed={failed})"
            ),
        },
        Err(err) => WakeDisplayOutcome::PowerTimerOnly {
            nudge_error: format!("{context}; elevated fallback failed: {err}"),
        },
    }
}

/// Finalizes a nonzero-timeout `wake_display_and_wait` call after the wait loop finishes.
///
/// Always returns `Err` when the display is still confirmed asleep at timeout regardless of
/// whether the input nudge itself appeared to succeed.
pub fn windows_wake_wait_result(
    display_still_asleep: bool,
    last_outcome: &WakeDisplayOutcome,
) -> Result<(), String> {
    if !display_still_asleep {
        return Ok(());
    }
    match last_outcome {
        WakeDisplayOutcome::PowerTimerOnly { nudge_error } => Err(format!(
            "display remained asleep after wake timeout ({nudge_error})"
        )),
        WakeDisplayOutcome::Woken => {
            Err("display remained asleep after wake timeout despite wake nudge".to_owned())
        }
    }
}

/// Returns `true` when Win32 `SYSTEM_POWER_STATUS.ACLineStatus` indicates AC/desktop power
/// (`1 = Online`, `255 = Unknown / no battery`; only `0 = Offline` indicates battery power).
#[must_use]
pub const fn windows_ac_line_status_is_ac(ac_line_status: u8) -> bool {
    ac_line_status != 0
}

/// Live local display power & session lock snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScreenPowerState {
    /// `true` when the primary display is currently powered off / asleep (`CGDisplayIsAsleep` on
    /// macOS; `GUID_CONSOLE_DISPLAY_STATE` / `GUID_MONITOR_POWER_ON` on Windows).
    pub display_asleep: bool,
    /// `true` when the desktop session is locked or on a secure login desktop.
    pub screen_locked: bool,
}

/// Policy controlling whether a desktop host prevents whole-machine System Sleep while idle.
///
/// Note: preventing System Sleep does **not** prevent Display Sleep — the screen still turns off
/// normally to save power while keeping network/relay reachability alive for remote wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostSleepPolicy {
    /// Prevent whole-machine System Sleep only while on AC / desktop power (release on battery).
    AcPowerOnly,
    /// Never hold an idle System Sleep assertion.
    Disabled,
}

/// Pure decision function for whether the host should hold a `PreventUserIdleSystemSleep` assertion.
#[must_use]
pub const fn should_hold_system_sleep_assertion(
    policy: HostSleepPolicy,
    on_ac_power: bool,
    has_active_remote_stream: bool,
) -> bool {
    if has_active_remote_stream {
        return true;
    }
    match policy {
        HostSleepPolicy::AcPowerOnly => on_ac_power,
        HostSleepPolicy::Disabled => false,
    }
}

/// Returns `true` when this machine is plugged into AC / desktop power (or battery state is N/A).
#[must_use]
pub fn is_on_ac_power() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::mac::workspace::is_on_ac_power()
    }
    #[cfg(target_os = "windows")]
    {
        crate::win::workspace::is_on_ac_power()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        true
    }
}

/// Queries live local display sleep and lock-screen state (lock-free & thread-safe).
#[must_use]
pub fn local_screen_state() -> ScreenPowerState {
    #[cfg(target_os = "macos")]
    {
        crate::mac::workspace::local_screen_state()
    }
    #[cfg(target_os = "windows")]
    {
        crate::win::workspace::local_screen_state()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        ScreenPowerState::default()
    }
}

/// Fast, lock-free check for whether the primary local display is currently powered off / asleep.
#[must_use]
pub fn is_display_asleep() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::mac::workspace::is_display_asleep()
    }
    #[cfg(target_os = "windows")]
    {
        crate::win::workspace::is_display_asleep()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// Wakes a sleeping display and returns whether both the power timer and wake input nudge
/// succeeded ([`WakeDisplayOutcome::Woken`]) or only the OS power timer succeeded while cursor
/// nudge injection was blocked ([`WakeDisplayOutcome::PowerTimerOnly`]).
pub fn wake_display_detailed() -> Result<WakeDisplayOutcome, String> {
    #[cfg(target_os = "macos")]
    {
        crate::mac::workspace::wake_display_detailed()
    }
    #[cfg(target_os = "windows")]
    {
        crate::win::workspace::wake_display_detailed()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Err("wake_display is only supported on macOS and Windows".to_owned())
    }
}

/// Wakes a sleeping display so lock-screen streaming works without injecting destructive keystrokes.
///
/// - **macOS**: Declares local user activity via `IOKit` `IOPMAssertionDeclareUserActivity`
///   (`kIOPMUserActiveLocal`) and, if the main display still reports asleep, emits a zero-delta
///   pointer pulse at the current location.
/// - **Windows**: Pulses `SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)`
///   (without `ES_CONTINUOUS`, so normal sleep timers remain intact) followed by a single atomic
///   zero-net-displacement absolute `SendInput` round-trip (or elevated-helper fallback on Secure
///   Desktop) so DPMS-off monitors wake reliably and DWM composes a fresh frame for DXGI.
pub fn wake_display() -> Result<(), String> {
    wake_display_detailed().map(|_| ())
}

/// Wakes a sleeping display and waits up to `timeout` for the primary panel to report awake.
pub fn wake_display_and_wait(timeout: Duration) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        crate::mac::workspace::wake_display_and_wait(timeout)
    }
    #[cfg(target_os = "windows")]
    {
        crate::win::workspace::wake_display_and_wait(timeout)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = timeout;
        Err("wake_display_and_wait is only supported on macOS and Windows".to_owned())
    }
}

/// RAII guard preventing whole-machine System Sleep (and macOS App Nap) while allowing Display Sleep.
#[derive(Debug)]
pub struct SystemSleepAssertionGuard {
    #[cfg(target_os = "macos")]
    _inner: crate::mac::workspace::MacPowerAssertion,
    #[cfg(target_os = "windows")]
    _inner: crate::win::workspace::WinPowerAssertion,
}

impl SystemSleepAssertionGuard {
    pub fn acquire(reason: &str) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            let inner = crate::mac::workspace::MacPowerAssertion::prevent_system_sleep(reason)?;
            Ok(Self { _inner: inner })
        }
        #[cfg(target_os = "windows")]
        {
            let inner = crate::win::workspace::WinPowerAssertion::prevent_system_sleep(reason)?;
            Ok(Self { _inner: inner })
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = reason;
            Ok(Self {})
        }
    }
}

/// RAII guard preventing both Display Sleep and System Sleep (and macOS App Nap) during an active
/// remote screen stream; released immediately when dropped.
#[derive(Debug)]
pub struct DisplaySleepAssertionGuard {
    #[cfg(target_os = "macos")]
    _inner: crate::mac::workspace::MacPowerAssertion,
    #[cfg(target_os = "windows")]
    _inner: crate::win::workspace::WinPowerAssertion,
}

impl DisplaySleepAssertionGuard {
    pub fn acquire(reason: &str) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            let inner = crate::mac::workspace::MacPowerAssertion::prevent_display_sleep(reason)?;
            Ok(Self { _inner: inner })
        }
        #[cfg(target_os = "windows")]
        {
            let inner = crate::win::workspace::WinPowerAssertion::prevent_display_sleep(reason)?;
            Ok(Self { _inner: inner })
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = reason;
            Ok(Self {})
        }
    }
}

/// Lets waits of a few milliseconds end on time while media is flowing.
///
/// Windows stretches such waits to its 15.6 ms tick by default. The send pacer then lets out about
/// one jumbo packet per tick, a third of a 30 Mbps target. Other systems need nothing.
#[derive(Debug)]
pub struct FineTimerGuard {
    #[cfg(target_os = "windows")]
    _inner: Option<crate::win::timer::FineTimer>,
}

impl FineTimerGuard {
    #[must_use]
    pub fn acquire() -> Self {
        Self {
            #[cfg(target_os = "windows")]
            _inner: crate::win::timer::FineTimer::acquire(),
        }
    }
}

/// Stateful host keep-awake controller that acquires/releases [`SystemSleepAssertionGuard`] only
/// on power-state transitions and guarantees cleanup on `Drop`.
#[derive(Debug, Default)]
pub struct HostWakeLockController {
    guard: Option<SystemSleepAssertionGuard>,
}

impl HostWakeLockController {
    #[must_use]
    pub const fn new() -> Self {
        Self { guard: None }
    }

    /// Reconciles the OS system-sleep assertion against `policy`, live AC power state, and active
    /// stream state. Returns `true` when the assertion is currently held.
    pub fn sync(&mut self, policy: HostSleepPolicy, has_active_remote_stream: bool) -> bool {
        let want =
            should_hold_system_sleep_assertion(policy, is_on_ac_power(), has_active_remote_stream);
        if want {
            if self.guard.is_none() {
                self.guard =
                    SystemSleepAssertionGuard::acquire("Unbezel AC Remote Wake Reachability").ok();
            }
        } else {
            self.guard = None;
        }
        self.guard.is_some()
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
            Err("privacy curtain is only supported on macOS and Windows".to_owned())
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

    #[cfg(target_os = "windows")]
    #[test]
    fn fine_timer_ends_short_waits_on_time() {
        let _timer = FineTimerGuard::acquire();
        let start = Instant::now();
        for _ in 0..20 {
            let _ = std::sync::Condvar::new()
                .wait_timeout(Mutex::new(()).lock().unwrap(), Duration::from_millis(2));
        }
        // 20 default ticks take more than 300 ms.
        assert!(
            start.elapsed() < Duration::from_millis(150),
            "{:?}",
            start.elapsed()
        );
    }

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
    fn host_sleep_policy_respects_ac_power_battery_and_active_streams() {
        // AC power keeps system awake (display may still sleep); battery releases when idle.
        assert!(should_hold_system_sleep_assertion(
            HostSleepPolicy::AcPowerOnly,
            true,
            false
        ));
        assert!(!should_hold_system_sleep_assertion(
            HostSleepPolicy::AcPowerOnly,
            false,
            false
        ));
        // Active remote stream keeps system awake even on battery or when idle keep-awake is disabled.
        assert!(should_hold_system_sleep_assertion(
            HostSleepPolicy::AcPowerOnly,
            false,
            true
        ));
        assert!(should_hold_system_sleep_assertion(
            HostSleepPolicy::Disabled,
            false,
            true
        ));
        assert!(!should_hold_system_sleep_assertion(
            HostSleepPolicy::Disabled,
            true,
            false
        ));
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
            let _ = is_on_ac_power();
            let _ = local_screen_state();
            let sys_guard = SystemSleepAssertionGuard::acquire("Unbezel Unit Test System Sleep");
            assert!(
                sys_guard.is_ok(),
                "PreventUserIdleSystemSleep assertion should succeed on macOS: {sys_guard:?}"
            );
            drop(sys_guard);
            let disp_guard = DisplaySleepAssertionGuard::acquire("Unbezel Unit Test Display Sleep");
            assert!(
                disp_guard.is_ok(),
                "PreventUserIdleDisplaySleep assertion should succeed on macOS: {disp_guard:?}"
            );
            drop(disp_guard);
        }
        #[cfg(target_os = "windows")]
        {
            let res = wake_display();
            assert!(
                res.is_ok(),
                "SetThreadExecutionState display wake should succeed on Windows: {res:?}"
            );
            let _ = is_on_ac_power();
            let _ = local_screen_state();
            let sys_guard = SystemSleepAssertionGuard::acquire("Unbezel Unit Test System Sleep");
            assert!(
                sys_guard.is_ok(),
                "PowerCreateRequest(SystemRequired) should succeed on Windows: {sys_guard:?}"
            );
            drop(sys_guard);
            let disp_guard = DisplaySleepAssertionGuard::acquire("Unbezel Unit Test Display Sleep");
            assert!(
                disp_guard.is_ok(),
                "PowerCreateRequest(DisplayRequired) should succeed on Windows: {disp_guard:?}"
            );
            drop(disp_guard);
        }
    }

    #[test]
    fn windows_power_state_and_wake_nudge_helpers_handle_boundaries() {
        // GUID_CONSOLE_DISPLAY_STATE: 0=Off, 1=On, 2=Dimmed, >2=unknown (conservative awake).
        assert!(windows_console_display_state_is_asleep(0));
        assert!(!windows_console_display_state_is_asleep(1));
        assert!(!windows_console_display_state_is_asleep(2));
        assert!(!windows_console_display_state_is_asleep(99));

        // GUID_MONITOR_POWER_ON: 0=Off, 1=On.
        assert!(windows_monitor_power_on_is_asleep(0));
        assert!(!windows_monitor_power_on_is_asleep(1));

        // AC line status: 0=Battery, 1=AC, 255=Unknown/Desktop.
        assert!(!windows_ac_line_status_is_ac(0));
        assert!(windows_ac_line_status_is_ac(1));
        assert!(windows_ac_line_status_is_ac(255));

        // Staggered dual-monitor geometry: monitor 0 is [0, 2560) x [0, 1440), monitor 1 sits
        // further right at [2560, 4480) x [400, 1480). Cursor at right edge of monitor 0 (x=2559,
        // y=100) has no monitor at x=2560 for y=100, so it MUST nudge inward to (2558, 100) —
        // never toward virtual_desktop.right (4480).
        let mon0 = PixelRect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        let vdesk = PixelRect {
            left: 0,
            top: 0,
            right: 4480,
            bottom: 1480,
        };
        assert_eq!(
            windows_wake_nudge_target(2559, 100, mon0, None, vdesk),
            Some((2558, 100))
        );
        assert_eq!(
            windows_wake_nudge_target(0, 100, mon0, None, vdesk),
            Some((1, 100))
        );
        // Active GetClipCursor tighter than monitor bounds must be respected (zero clamping).
        let clip = PixelRect {
            left: 500,
            top: 200,
            right: 600,
            bottom: 300,
        };
        assert_eq!(
            windows_wake_nudge_target(599, 250, mon0, Some(clip), vdesk),
            Some((598, 250))
        );
        assert_eq!(
            windows_wake_nudge_target(500, 250, mon0, Some(clip), vdesk),
            Some((501, 250))
        );
        // 1px-wide vertical clip falls back to vertical axis; 1x1 locked clip returns None.
        let vertical_clip = PixelRect {
            left: 100,
            top: 100,
            right: 101,
            bottom: 110,
        };
        assert_eq!(
            windows_wake_nudge_target(100, 109, mon0, Some(vertical_clip), vdesk),
            Some((100, 108))
        );
        let locked_clip = PixelRect {
            left: 100,
            top: 100,
            right: 101,
            bottom: 101,
        };
        assert_eq!(
            windows_wake_nudge_target(100, 100, mon0, Some(locked_clip), vdesk),
            None
        );
        // Negative-origin secondary monitor to the left of primary.
        let left_mon = PixelRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let neg_vdesk = PixelRect {
            left: -1920,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        assert_eq!(
            windows_wake_nudge_target(-1920, 500, left_mon, None, neg_vdesk),
            Some((-1919, 500))
        );
        assert_eq!(
            windows_wake_nudge_target(-1, 500, left_mon, None, neg_vdesk),
            Some((-2, 500))
        );

        // Power-monitor init retry policy: retries after cooldown, never duplicates running state.
        let cd = Duration::from_secs(5);
        assert!(windows_power_monitor_should_retry(false, None, cd));
        assert!(!windows_power_monitor_should_retry(true, None, cd));
        assert!(!windows_power_monitor_should_retry(
            false,
            Some(Duration::from_secs(2)),
            cd
        ));
        assert!(windows_power_monitor_should_retry(
            false,
            Some(Duration::from_secs(5)),
            cd
        ));
    }

    #[test]
    fn windows_wake_verification_and_timeout_helpers_distinguish_confirmed_degraded_and_asleep() {
        // Elevated wake verification: only confirmed zero-failure execution reports Woken;
        // enqueued-then-failed (`Ok(1)`) or unconfirmed (`Err`) MUST degrade to PowerTimerOnly.
        assert_eq!(
            windows_elevated_wake_verify_outcome("secure desktop", Ok(0)),
            WakeDisplayOutcome::Woken
        );
        assert!(matches!(
            windows_elevated_wake_verify_outcome("secure desktop", Ok(1)),
            WakeDisplayOutcome::PowerTimerOnly { ref nudge_error }
                if nudge_error.contains("failed=1")
        ));
        assert!(matches!(
            windows_elevated_wake_verify_outcome(
                "secure desktop",
                Err("confirmation timed out".to_owned()),
            ),
            WakeDisplayOutcome::PowerTimerOnly { ref nudge_error }
                if nudge_error.contains("confirmation timed out")
        ));

        // Nonzero wake_display_and_wait deadline: persistent display sleep MUST return Err even
        // when the input nudge itself reported Woken.
        assert!(windows_wake_wait_result(false, &WakeDisplayOutcome::Woken).is_ok());
        assert!(
            windows_wake_wait_result(
                false,
                &WakeDisplayOutcome::PowerTimerOnly {
                    nudge_error: "uipi".to_owned(),
                },
            )
            .is_ok()
        );
        assert!(
            windows_wake_wait_result(true, &WakeDisplayOutcome::Woken)
                .unwrap_err()
                .contains("remained asleep")
        );
        assert!(
            windows_wake_wait_result(
                true,
                &WakeDisplayOutcome::PowerTimerOnly {
                    nudge_error: "secure desktop blocked".to_owned(),
                },
            )
            .unwrap_err()
            .contains("secure desktop blocked")
        );
    }
}
