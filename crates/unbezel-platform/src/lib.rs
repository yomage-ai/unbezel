//! Thin OS glue layer for `unbezel` (Windows Win32, macOS CoreGraphics, and deterministic Mock).
//!
//! All OS-specific `unsafe` FFI calls are strictly confined to `win.rs` and `mac.rs`.

pub mod app_alert;
pub mod capture;
mod desktop;
pub use desktop::{DesktopGeometry, query_desktop};
pub mod dib;
pub mod display_profile;
pub mod error;
mod file_drag;
pub use file_drag::DragControl;
pub mod keymap_mac;
pub mod keymap_win;
pub mod latency;
pub mod mock;
pub mod privacy;
pub mod shortcut;
pub mod traits;
pub mod virtual_screen;
pub mod win_elevated;

#[cfg(target_os = "windows")]
pub mod win;

#[cfg(target_os = "macos")]
pub mod mac;

pub use app_alert::{
    AppAlertCallback, AppAlertWatcher, AppAlertWatcherConfig, AppBadgeSample, BadgeDiffTracker,
    DEFAULT_DEBOUNCE_WINDOW, DEFAULT_POLL_INTERVAL, LocalAppAlertEvent, LocalAppAlertKind,
    MAX_APP_ID_BYTES, MAX_APP_NAME_BYTES, MIN_POLL_INTERVAL, ParsedBadge,
    SUPPORTS_LOCAL_APP_ALERTS, derive_windows_app_identity, fallback_mac_app_id,
    friendly_windows_app_name, is_self_app, parse_badge_label, sanitize_app_id, sanitize_app_name,
    supports_local_app_alerts,
};
pub use display_profile::{
    DEFAULT_MAX_ASPECT_ERROR, DEFAULT_MAX_SIZE_ERROR, DisplayModeInfo, DisplayProfileChange,
    DisplayProfileGuard, DisplayProfileTarget, MIN_SAFE_DISPLAY_HEIGHT, MIN_SAFE_DISPLAY_WIDTH,
    list_display_modes, negotiate_display_profile, restore_display_profile,
    select_best_display_mode,
};
pub use error::PlatformError;
pub use latency::{
    CaptureDiagnostics, HookDispatcher, HookLatencySnapshot, HookLatencyTracker,
    InjectorDiagnostics,
};
pub use mock::MockPlatform;
pub use privacy::{
    DEFAULT_TRIPLE_ESC_WINDOW, DisplaySleepAssertionGuard, FineTimerGuard, HostSleepPolicy,
    HostWakeLockController, PRIVACY_CURTAIN_HINT, PixelRect, PrivacyCurtainConfig,
    PrivacyCurtainGuard, PrivacyEscapeCallback, ScreenPowerState, SystemSleepAssertionGuard,
    TripleEscTracker, WakeDisplayOutcome, is_display_asleep, is_on_ac_power, local_screen_state,
    lock_screen, should_hold_system_sleep_assertion, wake_display, wake_display_and_wait,
    wake_display_detailed,
};
pub use shortcut::{
    GlobalShortcut, GlobalShortcutCallback, GlobalShortcutEvent, GlobalShortcutId,
    GlobalShortcutManager, ShortcutModifiers, ShortcutRegisterOutcome,
};
pub use traits::{
    ClipboardBackend, CustomCommandSupport, EdgeCatcher, EncodedVideoCodec, EncodedVideoFrame,
    EncodedVideoStreamConfig, EncodedVideoStreamHandle, EncodedVideoStreamInfo, InputCapture,
    InputInjector, LocalClipboardMeta, PlatformBundle, PlatformEvent, ScreenCapture,
};
pub use win_elevated::WindowsElevatedInputStatus;

use unbezel_proto::DisplaySpec;

/// OS privacy permission category relevant to `unbezel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionKind {
    Accessibility,
    ScreenRecording,
    LocalNetwork,
}

/// Live snapshot of OS-level permissions required for input hooks and remote screen capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionStatus {
    pub accessibility: bool,
    pub screen_recording: bool,
    pub needs_accessibility_prompt: bool,
    pub needs_screen_recording_prompt: bool,
}

/// Checks OS privacy permissions (macOS TCC; Windows does not require separate Accessibility/Screen TCC prompts).
pub fn check_os_permissions() -> PermissionStatus {
    #[cfg(target_os = "macos")]
    {
        mac::check_permissions()
    }
    #[cfg(not(target_os = "macos"))]
    {
        PermissionStatus {
            accessibility: true,
            screen_recording: true,
            needs_accessibility_prompt: false,
            needs_screen_recording_prompt: false,
        }
    }
}

/// Requests an OS permission (shows native macOS prompt and registers this app in Privacy lists).
pub fn request_os_permission(kind: PermissionKind) -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::request_permission(kind)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = kind;
        true
    }
}

/// Plays a subtle non-blocking OS chime when an SMS verification code arrives on desktop.
pub fn play_otp_chime() {
    #[cfg(all(target_os = "macos", not(test)))]
    {
        let _ = std::thread::Builder::new()
            .name("unbezel-otp-chime".to_owned())
            .spawn(|| {
                let sound = [
                    "/System/Library/Sounds/Tink.aiff",
                    "/System/Library/Sounds/Pop.aiff",
                ]
                .into_iter()
                .find(|p| std::path::Path::new(p).exists());
                if let Some(path) = sound {
                    let _ = std::process::Command::new("/usr/bin/afplay")
                        .args(["-v", "0.35", path])
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            });
    }
    #[cfg(all(target_os = "windows", not(test)))]
    {
        win::play_otp_chime();
    }
}

/// Opens the relevant OS privacy / firewall settings panel.
pub fn open_permission_settings(kind: PermissionKind) -> Result<(), PlatformError> {
    #[cfg(target_os = "macos")]
    {
        mac::open_permission_settings(kind)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = kind;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", "ms-settings:windowsdefender"])
            .spawn()
            .map_err(|e| PlatformError::Os(format!("open Windows settings failed: {e}")))?;
        Ok(())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = kind;
        Ok(())
    }
}

/// Confines all macOS `NSPasteboard` access (`generalPasteboard` and `NSPasteboardNameDrag`)
/// to the `AppKit` main thread while a GUI `NSApplication` `RunLoop` is active, serializing Unbezel's
/// background clipboard/drag workers with CPUI and `AppKit` UI callbacks. No-op on non-macOS.
pub fn enable_gui_pasteboard_main_thread_mode() {
    #[cfg(target_os = "macos")]
    mac::enable_gui_pasteboard_main_thread_mode();
}

/// Signals macOS GUI shutdown so any background worker waiting on a main-thread `NSPasteboard`
/// dispatch wakes immediately instead of hanging during process exit. No-op on non-macOS.
pub fn shutdown_gui_pasteboard_main_thread_mode() {
    #[cfg(target_os = "macos")]
    mac::shutdown_gui_pasteboard_main_thread_mode();
}

/// Returns an opaque monotonic token for the OS drag-and-drop pasteboard when supported
/// (macOS `NSPasteboardNameDrag.changeCount`), enabling zero-false-positive detection of
/// active OS file/content drag sessions without polling during normal pointer movement.
pub fn os_drag_pasteboard_token() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        mac::drag_pasteboard_token()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Synchronously refreshes and returns the live drag-pasteboard token for one-shot cross-screen
/// drag handoffs (`return_drag`). Falls back to [`os_drag_pasteboard_token`] on non-macOS.
pub fn os_refresh_drag_pasteboard_token() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        mac::refresh_drag_pasteboard_token()
    }
    #[cfg(not(target_os = "macos"))]
    {
        os_drag_pasteboard_token()
    }
}

/// Invalidates the cached macOS drag-pasteboard baseline at a gesture boundary (such as mouse-up
/// or outbound drag completion) and schedules a fresh main-thread snapshot so stale tokens from
/// before the boundary can never be reused as a fresh gesture baseline. No-op on non-macOS.
pub fn os_invalidate_drag_pasteboard_baseline() {
    #[cfg(target_os = "macos")]
    mac::invalidate_drag_pasteboard_baseline();
}

/// Atomically verifies that the OS drag pasteboard changed from `baseline`, carries file types,
/// and reads the dragged file paths in one synchronized snapshot.
pub fn os_read_drag_if_changed(baseline: u64) -> Option<(u64, Vec<std::path::PathBuf>)> {
    #[cfg(target_os = "macos")]
    {
        mac::read_drag_if_changed(baseline)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = baseline;
        None
    }
}

/// Returns `true` when the OS drag-and-drop pasteboard currently contains file URLs or promised
/// files (macOS `NSPasteboardNameDrag`), preventing non-file drags (text/tabs) from opening the
/// Shared Coffee Table drawer.
pub fn os_drag_has_files() -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::drag_pasteboard_has_files()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Snapshots press-origin context outside the input hook on platforms that probe
/// live window state for drag detection (Windows). No-op on macOS.
pub fn prepare_os_drag_probe() {
    #[cfg(target_os = "windows")]
    {
        win::prepare_external_drag_probe();
    }
}

/// On Windows, returns `true` only while an external OLE/Shell drag-and-drop session is active
/// (excluding plain text selection, scrollbars, menus, window moves, and our own presses).
/// On macOS, fails closed (`false`) because macOS uses `NSPasteboardNameDrag` tokens instead of
/// OLE window heuristics.
pub fn os_external_drag_candidate() -> bool {
    #[cfg(target_os = "windows")]
    {
        win::external_drag_candidate()
    }
    #[cfg(target_os = "macos")]
    {
        false
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        true
    }
}

/// Matches the private window class (`CLIPBRDWNDCLASS`) that `ole32!DoDragDrop`
/// captures mouse input on while an OLE drag-and-drop loop is running.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn is_win_ole_drag_capture_class(class_utf16: &[u16]) -> bool {
    const OLE_DRAG_CLASS: &[u8] = b"CLIPBRDWNDCLASS";
    class_utf16.len() == OLE_DRAG_CLASS.len()
        && class_utf16
            .iter()
            .zip(OLE_DRAG_CLASS)
            .all(|(&w, &expected)| u8::try_from(w).is_ok_and(|b| b.eq_ignore_ascii_case(&expected)))
}

/// Selects a visible external `SysDragImage` owner PID and whether it is reliably
/// newer than the press-time baseline. When `baseline` is `None` (unavailable),
/// no image is marked new.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn select_visible_drag_image(
    images: &[(usize, u32)],
    baseline: Option<&[usize]>,
) -> Option<(u32, bool)> {
    if let Some(known) = baseline
        && let Some(&(_, pid)) = images.iter().find(|(hwnd, _)| !known.contains(hwnd))
    {
        return Some((pid, true));
    }
    images.first().map(|&(_, pid)| (pid, false))
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WindowsCaptureSample {
    pub(crate) menu_or_move_size: bool,
    pub(crate) capture_pid: Option<u32>,
    pub(crate) capture_is_ole_drag: bool,
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WindowsDragProbe {
    pub(crate) self_pid: u32,
    pub(crate) foreground: Option<WindowsCaptureSample>,
    pub(crate) foreground_window_pid: Option<u32>,
    pub(crate) press_origin_pid: Option<u32>,
    pub(crate) press_origin: Option<WindowsCaptureSample>,
    pub(crate) observed_ole_capture_pid: Option<u32>,
    pub(crate) visible_drag_image_pid: Option<u32>,
    pub(crate) drag_image_is_new: bool,
}

/// Pure classifier for Windows external drag-and-drop detection.
///
/// Prefers live OLE `DoDragDrop` capture (`CLIPBRDWNDCLASS`), rejects ordinary
/// non-OLE mouse captures (text selection, scrollbars, marquee selection, Chrome
/// tabs) and Unbezel's own windows, and correlates Shell `SysDragImage` fallbacks
/// to the current press or inaccessible elevated foreground process.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn classify_windows_external_drag(probe: &WindowsDragProbe) -> bool {
    if let Some(fg) = probe.foreground {
        if fg.menu_or_move_size || fg.capture_pid == Some(probe.self_pid) {
            return false;
        }
        if fg.capture_is_ole_drag && fg.capture_pid.is_some_and(|pid| pid != probe.self_pid) {
            return true;
        }
    }
    // Live-verified external OLE capture on another thread (e.g., a non-activating popup
    // that hid itself over Unbezel before press-origin lookup, or a separate STA drag thread)
    // takes precedence over asynchronously inferred press-origin hit-testing.
    if probe
        .observed_ole_capture_pid
        .is_some_and(|pid| pid != probe.self_pid)
    {
        return true;
    }
    if probe.press_origin_pid == Some(probe.self_pid) {
        return false;
    }
    if let Some(origin) = probe.press_origin {
        if origin.menu_or_move_size || origin.capture_pid == Some(probe.self_pid) {
            return false;
        }
        if origin.capture_is_ole_drag && origin.capture_pid.is_some_and(|pid| pid != probe.self_pid)
        {
            return true;
        }
    }

    // If an ordinary non-OLE control owns mouse capture (e.g., Edit, Chrome_WidgetWin_1,
    // SysListView32), reject unrelated desktop drag images; only allow a brand-new
    // Shell drag image owned by that same process (e.g., WinUI/UWP brokered drag).
    let non_ole_capture_pid = probe
        .foreground
        .and_then(|fg| fg.capture_pid)
        .or_else(|| probe.press_origin.and_then(|origin| origin.capture_pid));
    if let Some(cap_pid) = non_ole_capture_pid {
        return probe.drag_image_is_new
            && probe.visible_drag_image_pid == Some(cap_pid)
            && cap_pid != probe.self_pid;
    }

    let Some(img_pid) = probe.visible_drag_image_pid else {
        return false;
    };
    if img_pid == probe.self_pid {
        return false;
    }
    if probe.drag_image_is_new {
        return true;
    }
    probe.foreground.is_none()
        && (probe.foreground_window_pid == Some(img_pid) || probe.press_origin_pid == Some(img_pid))
}

pub const SUPPORTS_FILE_DRAG: bool = cfg!(any(target_os = "macos", windows));

/// Starts a native OS drag-and-drop session carrying local files/folders out of Unbezel's UI
/// (e.g., dragging from the Shared Coffee Table onto Desktop, Finder, or another app).
pub fn start_os_file_drag(paths: &[std::path::PathBuf]) -> Result<(), PlatformError> {
    #[cfg(target_os = "macos")]
    {
        mac::start_file_drag(paths)
    }
    #[cfg(windows)]
    {
        win::drag::start_local(paths)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = paths;
        Err(PlatformError::Unsupported(
            "此平台请点击卡片下载".to_owned(),
        ))
    }
}

/// A promised path is relative to the private staging directory. The callback
/// runs only when the receiver requests the contents of a dropped item.
pub type PrepareDroppedFile =
    std::sync::Arc<dyn Fn(&std::path::Path) -> Result<std::path::PathBuf, String> + Send + Sync>;

pub fn start_os_promised_file_drag(
    entries: &[(std::path::PathBuf, bool)],
    prepare: &PrepareDroppedFile,
) -> Result<(), PlatformError> {
    #[cfg(target_os = "macos")]
    {
        // Finder requests one promise per root. Explorer enumerates nested files too.
        let roots: Vec<_> = entries
            .iter()
            .filter(|(p, _)| p.components().count() == 1)
            .cloned()
            .collect();
        mac::start_promised_drag(&roots, prepare)
    }
    #[cfg(windows)]
    {
        win::drag::start_promised(entries, prepare)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (entries, prepare);
        Err(PlatformError::Unsupported("此平台请点击卡片下载".into()))
    }
}

/// Returns `true` while Unbezel itself owns an active native OS outbound file drag session.
pub fn os_outbound_drag_active() -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::is_outbound_drag_active()
    }
    #[cfg(windows)]
    {
        win::drag::active()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}

/// Clears the outbound file-drag active guard (called on global mouse-up).
pub fn clear_os_outbound_drag() {
    #[cfg(target_os = "macos")]
    {
        mac::clear_outbound_drag();
    }
}

/// Intercepts internal Windows elevated service & helper CLI modes (`--windows-service`,
/// `--elevated-input-agent`, `--ensure-windows-service`, `--remove-windows-service`, and legacy
/// `--elevated-input-helper`, `--setup-elevated-helper`, `--remove-elevated-helper`) before GUI
/// initialization.
///
/// Returns `Some(exit_code)` when a service/helper mode ran and the caller should exit immediately.
pub fn maybe_run_windows_helper_cli() -> Option<i32> {
    #[cfg(target_os = "windows")]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.iter().any(|a| a == "--windows-service") {
            return Some(win_elevated::run_windows_service());
        }
        if args.iter().any(|a| a == "--elevated-input-agent") {
            return Some(win_elevated::run_elevated_input_agent());
        }
        if args.iter().any(|a| a == "--ensure-windows-service") {
            return Some(win_elevated::run_ensure_windows_service_cli());
        }
        if args.iter().any(|a| a == "--remove-windows-service") {
            return Some(win_elevated::run_remove_windows_service_cli());
        }
        if args.iter().any(|a| a == "--elevated-input-helper") {
            return Some(win_elevated::run_elevated_input_helper());
        }
        if args.iter().any(|a| a == "--setup-elevated-helper") {
            return Some(win_elevated::run_setup_elevated_helper_cli());
        }
        if args.iter().any(|a| a == "--remove-elevated-helper") {
            return Some(win_elevated::run_remove_elevated_helper_cli());
        }
        None
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Returns `true` on Windows when `UnbezelInputService` is registered in SCM.
pub fn windows_input_service_installed() -> bool {
    #[cfg(target_os = "windows")]
    {
        win_elevated::query_windows_service_status().0
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Stops `UnbezelInputService` cleanly on Windows before in-place binary upgrades.
pub fn stop_windows_input_service(max_wait: std::time::Duration) -> bool {
    #[cfg(target_os = "windows")]
    {
        win_elevated::stop_windows_service_and_wait(max_wait)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = max_wait;
        true
    }
}

/// Launches an executable elevated via Windows `ShellExecuteExW("runas")` without waiting.
pub fn run_windows_elevated_detached(
    exe: &std::path::Path,
    args: &str,
) -> Result<(), PlatformError> {
    #[cfg(target_os = "windows")]
    {
        win_elevated::shell_execute_runas_detached(exe, args).map_err(PlatformError::Os)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (exe, args);
        Err(PlatformError::Unsupported(
            "runas elevation is only supported on Windows".to_owned(),
        ))
    }
}

/// Relaunches `exe` in the interactive user's non-elevated Medium-IL session on Windows.
pub fn relaunch_windows_deelevated(exe: &std::path::Path) {
    #[cfg(target_os = "windows")]
    {
        win_elevated::relaunch_deelevated(exe);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = exe;
    }
}

/// Relaunches `exe` into the target interactive desktop user's Medium-IL session from `LocalSystem`
/// (preserving the user's `USERPROFILE`/`APPDATA` environment), falling back to `explorer.exe`.
pub fn relaunch_windows_in_user_session(exe: &std::path::Path, session_id: Option<u32>) {
    #[cfg(target_os = "windows")]
    {
        win_elevated::relaunch_deelevated_in_session(exe, session_id);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (exe, session_id);
    }
}

/// Requests the running `LocalSystem` Session-N `UnbezelInputService` agent to verify and apply
/// an Ed25519-signed update with zero UAC prompts.
pub fn request_windows_signed_service_update(
    req: &win_elevated::ElevatedUpdateRequest,
    wait_timeout: std::time::Duration,
) -> Result<(), PlatformError> {
    #[cfg(target_os = "windows")]
    {
        win_elevated::request_signed_service_update(req, wait_timeout).map_err(|err| match err {
            win_elevated::ConnectElevatedError::Outdated(msg) => {
                PlatformError::PermissionDenied(msg)
            }
            win_elevated::ConnectElevatedError::Other(msg) => PlatformError::Os(msg),
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (req, wait_timeout);
        Err(PlatformError::Unsupported(
            "Windows LocalSystem signed service update is only supported on Windows".to_owned(),
        ))
    }
}

/// Re-verifies a `ProtectedUpdateJob` descriptor inside `<ProgramData>\Unbezel\elevated\update-staging\`
/// before `--apply-signed-service-update` verifies its Ed25519 signature and swaps binaries.
pub fn verify_windows_protected_update_job(
    job_path: &std::path::Path,
) -> Result<win_elevated::ProtectedUpdateJob, PlatformError> {
    #[cfg(target_os = "windows")]
    {
        win_elevated::verify_protected_update_job(job_path).map_err(PlatformError::PermissionDenied)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = job_path;
        Err(PlatformError::Unsupported(
            "Windows protected update job verification is only supported on Windows".to_owned(),
        ))
    }
}

/// Refreshes and restarts `UnbezelInputService` using an already-verified binary inside Admin-only
/// staging without ever executing a binary from a user-writable custom install directory as `LocalSystem`.
pub fn refresh_windows_service_from_verified_binary(
    verified_binary: &std::path::Path,
    target_client_exe: &std::path::Path,
    new_version: &str,
) -> Result<(), PlatformError> {
    #[cfg(target_os = "windows")]
    {
        win_elevated::refresh_service_from_verified_binary(
            verified_binary,
            target_client_exe,
            new_version,
        )
        .map_err(PlatformError::Os)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (verified_binary, target_client_exe, new_version);
        Err(PlatformError::Unsupported(
            "Windows service refresh is only supported on Windows".to_owned(),
        ))
    }
}

/// Starts `UnbezelInputService` best-effort (used to recover after a rolled-back update on Windows).
pub fn start_windows_input_service(timeout: std::time::Duration) -> bool {
    #[cfg(target_os = "windows")]
    {
        win_elevated::start_windows_service_and_wait(timeout)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = timeout;
        false
    }
}

/// Returns current Windows elevated input status without spawning subprocesses (non-Windows returns `supported: false`).
pub fn windows_elevated_input_status() -> WindowsElevatedInputStatus {
    #[cfg(target_os = "windows")]
    {
        win::elevated_input_status()
    }
    #[cfg(not(target_os = "windows"))]
    {
        WindowsElevatedInputStatus::default()
    }
}

/// Refreshes cached Windows Task Scheduler state (`schtasks /Query`) and returns the latest status.
/// Call from a blocking thread during startup, toggle, or manual refresh.
pub fn refresh_windows_elevated_input_status() -> WindowsElevatedInputStatus {
    #[cfg(target_os = "windows")]
    {
        win::refresh_elevated_input_status()
    }
    #[cfg(not(target_os = "windows"))]
    {
        WindowsElevatedInputStatus::default()
    }
}

/// Registers the on-demand High-IL scheduled task on Windows via a single UAC prompt.
pub fn setup_windows_elevated_input() -> Result<(), PlatformError> {
    #[cfg(target_os = "windows")]
    {
        win::setup_elevated_input_task()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(PlatformError::Unsupported(
            "elevated input helper is only needed on Windows".to_owned(),
        ))
    }
}

/// Removes the on-demand High-IL scheduled task on Windows via a single UAC prompt.
pub fn remove_windows_elevated_input() -> Result<(), PlatformError> {
    #[cfg(target_os = "windows")]
    {
        win::remove_elevated_input_task()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(PlatformError::Unsupported(
            "elevated input helper is only needed on Windows".to_owned(),
        ))
    }
}

/// Launches (without UAC via the registered scheduled task) and connects the Windows elevated input helper.
pub fn connect_windows_elevated_input() -> Result<(), PlatformError> {
    #[cfg(target_os = "windows")]
    {
        win::connect_elevated_input_helper()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

/// Detaches and cleanly shuts down any active Windows elevated input helper.
/// Returns `true` when termination is confirmed (always `true` on non-Windows platforms).
pub fn disconnect_windows_elevated_input() -> bool {
    #[cfg(target_os = "windows")]
    {
        win::disconnect_elevated_input_helper()
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

/// The docked drawer lives on the primary work area. Hook coordinates can
/// instead cover a virtual desktop that begins left of or above that screen.
#[derive(Debug, Clone, Copy)]
pub struct DrawerScreen {
    pub display: DisplaySpec,
    pub logical_origin: (f32, f32),
    pub hook_origin: (f32, f32),
}

impl DrawerScreen {
    pub fn query(display: DisplaySpec) -> Self {
        #[cfg(windows)]
        if let Some(screen) = win::drawer_screen(display) {
            return screen;
        }
        Self {
            display,
            logical_origin: (0.0, 0.0),
            hook_origin: (0.0, 0.0),
        }
    }

    pub fn local(&self, x: f32, y: f32) -> (f32, f32) {
        (x - self.hook_origin.0, y - self.hook_origin.1)
    }
}

/// Queries the primary display's pixel resolution and physical millimeter dimensions.
pub fn query_primary_display() -> DisplaySpec {
    #[cfg(target_os = "windows")]
    {
        win::query_primary_display()
    }
    #[cfg(target_os = "macos")]
    {
        mac::query_primary_display()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0)
    }
}

/// Starts the native OS platform bundle (capture hooks, input injector, clipboard, edge catcher).
pub fn start_native_platform() -> Result<PlatformBundle, PlatformError> {
    #[cfg(target_os = "windows")]
    {
        win::start_windows_platform()
    }
    #[cfg(target_os = "macos")]
    {
        mac::start_macos_platform()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Err(PlatformError::Unsupported(
            "native input hooks are implemented for Windows and macOS; use MockPlatform on this OS"
                .to_owned(),
        ))
    }
}

/// Starts a strictly non-privileged passive viewer platform bundle without OS input hooks or
/// synthetic input injection.
///
/// Used for viewer-only / isolated test sessions on macOS when Accessibility permission is not
/// granted to the launching terminal: every local input injection call still returns
/// `PlatformError::PermissionDenied`, and `ScreenCapture` still enforces OS Screen Recording TCC.
pub fn start_passive_viewer_platform() -> PlatformBundle {
    let (tx, rx) = std::sync::mpsc::sync_channel(16);
    let backend = std::sync::Arc::new(PassiveViewerInput { _keep_tx: tx });
    PlatformBundle {
        capture: backend.clone(),
        injector: backend.clone(),
        clipboard: create_local_clipboard(),
        edge_catcher: backend,
        screen_capture: create_local_screen_capture(),
        events: rx,
    }
}

#[derive(Debug)]
struct PassiveViewerInput {
    _keep_tx: std::sync::mpsc::SyncSender<PlatformEvent>,
}

impl InputCapture for PassiveViewerInput {
    fn set_capture_locked(&self, _locked: bool) -> Result<(), PlatformError> {
        Ok(())
    }

    fn release_and_warp(&self, _x_px: f32, _y_px: f32) -> Result<(), PlatformError> {
        Ok(())
    }

    fn hook_latency_snapshot(&self) -> HookLatencySnapshot {
        HookLatencySnapshot::default()
    }

    fn capture_diagnostics(&self) -> CaptureDiagnostics {
        CaptureDiagnostics {
            backend: "passive-viewer".to_owned(),
            ..CaptureDiagnostics::default()
        }
    }
}

impl InputInjector for PassiveViewerInput {
    fn move_delta(&self, _dx: f32, _dy: f32) -> Result<(), PlatformError> {
        Err(PlatformError::PermissionDenied(
            "viewer-only mode: local input injection is disabled".to_owned(),
        ))
    }

    fn warp_absolute(&self, _x_px: f32, _y_px: f32) -> Result<(), PlatformError> {
        Err(PlatformError::PermissionDenied(
            "viewer-only mode: local input injection is disabled".to_owned(),
        ))
    }

    fn scroll(&self, _dx: f32, _dy: f32) -> Result<(), PlatformError> {
        Err(PlatformError::PermissionDenied(
            "viewer-only mode: local input injection is disabled".to_owned(),
        ))
    }

    fn key(
        &self,
        _code: unbezel_proto::KeyCode,
        _state: unbezel_proto::KeyState,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::PermissionDenied(
            "viewer-only mode: local input injection is disabled".to_owned(),
        ))
    }

    fn mouse_button(
        &self,
        _button: unbezel_proto::MouseButton,
        _state: unbezel_proto::ButtonState,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::PermissionDenied(
            "viewer-only mode: local input injection is disabled".to_owned(),
        ))
    }

    fn type_text(&self, _text: &str) -> Result<(), PlatformError> {
        Err(PlatformError::PermissionDenied(
            "viewer-only mode: local input injection is disabled".to_owned(),
        ))
    }

    fn release_all(&self) -> Result<(), PlatformError> {
        Ok(())
    }

    fn cursor_position(&self) -> (f32, f32) {
        (0.0, 0.0)
    }

    fn held_keys(&self) -> Vec<unbezel_proto::KeyCode> {
        Vec::new()
    }

    fn held_buttons(&self) -> Vec<unbezel_proto::MouseButton> {
        Vec::new()
    }

    fn injector_diagnostics(&self) -> InjectorDiagnostics {
        InjectorDiagnostics {
            backend: "passive-viewer".to_owned(),
            ..InjectorDiagnostics::default()
        }
    }
}

impl EdgeCatcher for PassiveViewerInput {
    fn set_active_edge(
        &self,
        _edge: Option<unbezel_proto::Edge>,
        _shelf_item_count: usize,
    ) -> Result<(), PlatformError> {
        Ok(())
    }
}

/// Creates a standalone local OS clipboard backend without starting input hooks
/// or requiring Accessibility permission.
pub fn create_local_clipboard() -> std::sync::Arc<dyn ClipboardBackend> {
    #[cfg(target_os = "windows")]
    {
        win::create_local_clipboard()
    }
    #[cfg(target_os = "macos")]
    {
        mac::create_local_clipboard()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::sync::Arc::new(UnsupportedClipboard)
    }
}

/// Creates a standalone local OS screen capture backend without starting input hooks.
pub fn create_local_screen_capture() -> std::sync::Arc<dyn ScreenCapture> {
    #[cfg(target_os = "windows")]
    {
        win::create_local_screen_capture()
    }
    #[cfg(target_os = "macos")]
    {
        mac::create_local_screen_capture()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::sync::Arc::new(UnsupportedScreenCapture)
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[derive(Debug)]
struct UnsupportedScreenCapture;

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
impl ScreenCapture for UnsupportedScreenCapture {
    fn capture_screen(
        &self,
        _req: &unbezel_proto::ScreenCaptureRequest,
    ) -> Result<unbezel_proto::CapturedScreen, PlatformError> {
        Err(PlatformError::Unsupported(
            "native local screen capture backend is not implemented on this OS".to_owned(),
        ))
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[derive(Debug)]
struct UnsupportedClipboard;

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
impl ClipboardBackend for UnsupportedClipboard {
    fn read_local_meta(&self) -> Result<Option<LocalClipboardMeta>, PlatformError> {
        Err(PlatformError::Unsupported(
            "native local clipboard backend is not implemented on this OS".to_owned(),
        ))
    }

    fn read_local_bytes(&self, _mime_type: &str) -> Result<Vec<u8>, PlatformError> {
        Err(PlatformError::Unsupported(
            "native local clipboard backend is not implemented on this OS".to_owned(),
        ))
    }

    fn advertise_remote_lazy(
        &self,
        _offer: &unbezel_proto::PayloadOffer,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "native local clipboard backend is not implemented on this OS".to_owned(),
        ))
    }

    fn write_local_bytes(&self, _mime_type: &str, _bytes: &[u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "native local clipboard backend is not implemented on this OS".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        WindowsCaptureSample, WindowsDragProbe, classify_windows_external_drag,
        is_win_ole_drag_capture_class, select_visible_drag_image,
    };

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn ole_drag_capture_class_matches_clipbrdwndclass_only() {
        assert!(is_win_ole_drag_capture_class(&utf16("CLIPBRDWNDCLASS")));
        assert!(is_win_ole_drag_capture_class(&utf16("clipbrdwndclass")));
        for non_drag in [
            "",
            "CLIPBRDWNDCLASS2",
            "CLIPBRDWNDCLAS",
            "Chrome_WidgetWin_1",
            "Edit",
            "RichEditD2DPT",
            "DirectUIHWND",
            "SysListView32",
            "CASCADIA_HOSTING_WINDOW_CLASS",
            "CLIPBRDWNDCLAS中",
        ] {
            assert!(
                !is_win_ole_drag_capture_class(&utf16(non_drag)),
                "unexpected match for `{non_drag}`"
            );
        }
    }

    #[test]
    fn classifier_rejects_ordinary_text_selection_and_unrelated_stale_drag_images() {
        let base = WindowsDragProbe {
            self_pid: 100,
            foreground: Some(WindowsCaptureSample {
                capture_pid: Some(200),
                capture_is_ole_drag: false,
                menu_or_move_size: false,
            }),
            foreground_window_pid: Some(200),
            press_origin_pid: Some(200),
            ..WindowsDragProbe::default()
        };
        assert!(!classify_windows_external_drag(&base));

        // Even if an unrelated process left a visible SysDragImage on the desktop,
        // active non-OLE capture (e.g., an Edit or browser text selection) must reject it.
        assert!(!classify_windows_external_drag(&WindowsDragProbe {
            visible_drag_image_pid: Some(300),
            drag_image_is_new: true,
            ..base
        }));
        assert!(!classify_windows_external_drag(&WindowsDragProbe {
            visible_drag_image_pid: Some(200),
            drag_image_is_new: false,
            ..base
        }));

        // Selection without mouse capture must also reject a pre-existing stale SysDragImage.
        assert!(!classify_windows_external_drag(&WindowsDragProbe {
            foreground: Some(WindowsCaptureSample::default()),
            visible_drag_image_pid: Some(300),
            drag_image_is_new: false,
            ..base
        }));

        // Menus, move/size loops, and Unbezel's own windows are always rejected.
        assert!(!classify_windows_external_drag(&WindowsDragProbe {
            foreground: Some(WindowsCaptureSample {
                menu_or_move_size: true,
                capture_pid: Some(200),
                capture_is_ole_drag: true,
            }),
            observed_ole_capture_pid: Some(200),
            visible_drag_image_pid: Some(200),
            drag_image_is_new: true,
            ..base
        }));
        assert!(!classify_windows_external_drag(&WindowsDragProbe {
            foreground: Some(WindowsCaptureSample {
                capture_pid: Some(100),
                capture_is_ole_drag: true,
                menu_or_move_size: false,
            }),
            ..base
        }));
        // Unbezel's own non-activating drawer drag (no external OLE capture) stays rejected.
        assert!(!classify_windows_external_drag(&WindowsDragProbe {
            foreground: Some(WindowsCaptureSample::default()),
            press_origin_pid: Some(100),
            visible_drag_image_pid: Some(200),
            drag_image_is_new: true,
            ..base
        }));
    }

    #[test]
    fn classifier_accepts_ole_capture_non_activating_multithread_and_elevated_shell_drags() {
        // 1. Standard foreground OLE DoDragDrop (file or dragged text).
        assert!(classify_windows_external_drag(&WindowsDragProbe {
            self_pid: 100,
            foreground: Some(WindowsCaptureSample {
                capture_pid: Some(200),
                capture_is_ole_drag: true,
                menu_or_move_size: false,
            }),
            foreground_window_pid: Some(200),
            press_origin_pid: Some(200),
            ..WindowsDragProbe::default()
        }));

        // 2. Non-activating popup that hid itself over Unbezel (so async WindowFromPoint
        //    resolved to self_pid) or separate STA drag thread observed via WinEvent.
        assert!(classify_windows_external_drag(&WindowsDragProbe {
            self_pid: 100,
            foreground: Some(WindowsCaptureSample::default()),
            foreground_window_pid: Some(200),
            press_origin_pid: Some(100),
            observed_ole_capture_pid: Some(300),
            ..WindowsDragProbe::default()
        }));

        // 3. Elevated Explorer under UIPI: GetGUIThreadInfo is unavailable, correlated SysDragImage matches.
        assert!(classify_windows_external_drag(&WindowsDragProbe {
            self_pid: 100,
            foreground: None,
            foreground_window_pid: Some(400),
            press_origin_pid: Some(400),
            visible_drag_image_pid: Some(400),
            drag_image_is_new: false,
            ..WindowsDragProbe::default()
        }));
        // Inaccessible GUI info must still ignore an unrelated pre-existing SysDragImage.
        assert!(!classify_windows_external_drag(&WindowsDragProbe {
            self_pid: 100,
            foreground: None,
            foreground_window_pid: Some(400),
            press_origin_pid: Some(400),
            visible_drag_image_pid: Some(500),
            drag_image_is_new: false,
            ..WindowsDragProbe::default()
        }));

        // 4. Fresh UWP/WinUI brokered drag image created during this press.
        assert!(classify_windows_external_drag(&WindowsDragProbe {
            self_pid: 100,
            foreground: Some(WindowsCaptureSample::default()),
            foreground_window_pid: Some(200),
            press_origin_pid: Some(200),
            visible_drag_image_pid: Some(600),
            drag_image_is_new: true,
            ..WindowsDragProbe::default()
        }));

        // 5. Missing baseline (`None`) never marks drag images as new; sampled baselines
        //    track every pre-existing handle and flag only genuinely new ones.
        assert_eq!(
            select_visible_drag_image(&[(1, 200), (2, 300)], None),
            Some((200, false))
        );
        assert_eq!(
            select_visible_drag_image(&[(1, 200), (2, 300)], Some(&[1, 2])),
            Some((200, false))
        );
        assert_eq!(
            select_visible_drag_image(&[(1, 200), (2, 300), (3, 400)], Some(&[1, 2])),
            Some((400, true))
        );
        assert_eq!(
            select_visible_drag_image(&[(3, 400)], Some(&[])),
            Some((400, true))
        );
    }
}
