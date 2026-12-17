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

#[cfg(target_os = "windows")]
pub mod win;

#[cfg(target_os = "macos")]
pub mod mac;

pub use error::PlatformError;
pub use latency::{HookDispatcher, HookLatencySnapshot, HookLatencyTracker};
pub use mock::MockPlatform;
pub use traits::{
    ClipboardBackend, EdgeCatcher, InputCapture, InputInjector, LocalClipboardMeta,
    PlatformBundle, PlatformEvent, ScreenCapture,
};

use unbezel_proto::DisplaySpec;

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
