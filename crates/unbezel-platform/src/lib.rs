//! Thin OS glue layer for `unbezel` (Windows Win32, macOS CoreGraphics, and deterministic Mock).
//!
//! All OS-specific `unsafe` FFI calls are strictly confined to `win.rs` and `mac.rs`.

pub mod capture;
pub mod error;
pub mod keymap_mac;
pub mod keymap_win;
pub mod latency;
pub mod mock;
pub mod traits;
pub mod win_elevated;

#[cfg(target_os = "windows")]
pub mod win;

#[cfg(target_os = "macos")]
pub mod mac;

pub use error::PlatformError;
pub use latency::{
    CaptureDiagnostics, HookDispatcher, HookLatencySnapshot, HookLatencyTracker,
    InjectorDiagnostics,
};
pub use mock::MockPlatform;
pub use traits::{
    ClipboardBackend, EdgeCatcher, InputCapture, InputInjector, LocalClipboardMeta,
    PlatformBundle, PlatformEvent, ScreenCapture,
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
                let sound = ["/System/Library/Sounds/Tink.aiff", "/System/Library/Sounds/Pop.aiff"]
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

/// Returns `true` while another app runs an OS drag-and-drop session that started at
/// `origin_px`. Only Windows can tell; platforms with a drag pasteboard use that instead.
pub fn os_external_drag_active(origin_px: (f32, f32)) -> bool {
    #[cfg(windows)]
    {
        win::external_drag_active(origin_px)
    }
    #[cfg(not(windows))]
    {
        let _ = origin_px;
        true
    }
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

/// Intercepts internal Windows elevated helper CLI modes (`--elevated-input-helper`,
/// `--setup-elevated-helper`, `--remove-elevated-helper`) before GUI initialization.
///
/// Returns `Some(exit_code)` when a helper mode ran and the caller should exit immediately.
pub fn maybe_run_windows_helper_cli() -> Option<i32> {
    #[cfg(target_os = "windows")]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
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
