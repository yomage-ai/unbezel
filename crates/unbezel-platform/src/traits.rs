use std::{
    path::PathBuf,
    sync::{Arc, mpsc::Receiver},
};

use unbezel_proto::{
    ButtonState, CapturedScreen, DeviceId, Edge, KeyCode, KeyState, MouseButton, PayloadId,
    PayloadOffer, ScreenCaptureRequest,
};

use crate::{
    error::PlatformError,
    latency::{CaptureDiagnostics, HookLatencySnapshot, InjectorDiagnostics},
};

/// Events emitted from the OS hook/clipboard/edge-catcher shell into the runtime.
#[derive(Debug, Clone, PartialEq)]
pub enum PlatformEvent {
    PointerMove {
        x_px: f32,
        y_px: f32,
        dx_px: f32,
        dy_px: f32,
        now_ms: u64,
    },
    PointerDelta {
        dx_px: f32,
        dy_px: f32,
        now_ms: u64,
    },
    Scroll {
        dx: f32,
        dy: f32,
        now_ms: u64,
    },
    Key {
        code: KeyCode,
        state: KeyState,
        now_ms: u64,
    },
    MouseButton {
        button: MouseButton,
        state: ButtonState,
    },
    ForegroundApp {
        app_name: Option<String>,
        fullscreen: bool,
    },
    ClipboardChanged {
        sequence: u64,
        mime_types: Vec<String>,
        total_bytes: u64,
    },
    EdgeFilesDropped {
        edge: Edge,
        paths: Vec<PathBuf>,
        now_ms: u64,
    },
    /// Emitted when an external OS drag-and-drop capture becomes active (Windows `WinEvent`),
    /// allowing the runtime to re-evaluate a stationary drag waiting at a drop target.
    ExternalDragStarted,
}

/// Lightweight local clipboard inspection result (no full copy for lazy advertisement).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalClipboardMeta {
    pub sequence: u64,
    pub mime_types: Vec<String>,
    pub total_bytes: u64,
}

/// Host input capture control (passive edge watching vs active locked capture).
pub trait InputCapture: Send + Sync + std::fmt::Debug {
    fn set_capture_locked(&self, locked: bool) -> Result<(), PlatformError>;
    /// Enables or disables keyboard-only passthrough interception for focused remote control
    /// viewer windows (mouse stays unlocked locally while physical keyboard events flow directly
    /// to the remote peer).
    fn set_keyboard_passthrough(&self, _enabled: bool) -> Result<(), PlatformError> {
        Ok(())
    }
    fn release_and_warp(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError>;
    fn hook_latency_snapshot(&self) -> HookLatencySnapshot;

    /// Read the native drag pasteboard only from the runtime, never the input hook.
    fn drag_pasteboard_token(&self) -> Option<u64> {
        crate::os_drag_pasteboard_token()
    }

    fn drag_has_files(&self) -> bool {
        crate::os_drag_has_files()
    }

    /// Snapshot press-origin context outside the input hook when a local left press starts
    /// (no-op on macOS so Finder drag start remains zero-IPC).
    fn prepare_drag_probe(&self) {
        crate::prepare_os_drag_probe();
    }

    /// On platforms without a readable drag pasteboard (Windows), reports whether
    /// an external OS drag-and-drop session is active (excluding text selection,
    /// window moves, menus, and drags owned by this process).
    fn external_drag_candidate(&self) -> bool {
        crate::os_external_drag_candidate()
    }

    /// Returns detailed capture telemetry (backend, hook latency, tap timeouts, recenter warps).
    fn capture_diagnostics(&self) -> CaptureDiagnostics {
        CaptureDiagnostics {
            backend: "unknown".to_owned(),
            hook_latency: self.hook_latency_snapshot(),
            ..CaptureDiagnostics::default()
        }
    }

    /// Updates cached display bounds / anchor coordinates after live display resolution changes.
    fn update_display_bounds(&self, _display: unbezel_proto::DisplaySpec) {}
}

/// Synthetic input injection on the receiving OS.
pub trait InputInjector: Send + Sync + std::fmt::Debug {
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError>;
    fn warp_absolute(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError>;
    fn scroll(&self, dx: f32, dy: f32) -> Result<(), PlatformError>;
    fn key(&self, code: KeyCode, state: KeyState) -> Result<(), PlatformError>;
    fn mouse_button(&self, button: MouseButton, state: ButtonState) -> Result<(), PlatformError>;
    /// Injects Unicode text directly into the focused control on the receiving OS.
    fn type_text(&self, text: &str) -> Result<(), PlatformError>;
    /// Releases all synthetic keys and buttons tracked as currently held on this receiver.
    fn release_all(&self) -> Result<(), PlatformError>;
    /// Returns the last known or OS-reported logical cursor coordinates `(x_px, y_px)`.
    fn cursor_position(&self) -> (f32, f32);
    /// Returns keys currently held via synthetic injection.
    fn held_keys(&self) -> Vec<KeyCode>;
    /// Returns mouse buttons currently held via synthetic injection.
    fn held_buttons(&self) -> Vec<MouseButton>;

    /// Returns synthetic input injection telemetry (latency, UIPI blocks, elevated helper status).
    fn injector_diagnostics(&self) -> InjectorDiagnostics {
        InjectorDiagnostics {
            backend: "unknown".to_owned(),
            ..InjectorDiagnostics::default()
        }
    }

    /// Updates cached display bounds used for cursor clamping / absolute warping.
    fn update_display_bounds(&self, _display: unbezel_proto::DisplaySpec) {}

    /// Input on macOS is relative to the primary panel, even if a display
    /// extends the desktop into negative coordinates.
    fn update_desktop_bounds(&self, display: unbezel_proto::DisplaySpec, _primary_offset: (f32, f32)) {
        self.update_display_bounds(display);
    }

    /// Cumulative count of OS-level injection denials (e.g., Windows UIPI blocking `SendInput`).
    fn uipi_blocked_count(&self) -> u64 {
        0
    }

    /// Triggers the OS Secure Attention Sequence (`Ctrl+Alt+Del` on Windows lock screen / UAC).
    ///
    /// On Windows this routes through the elevated input helper (`sas.dll!SendSAS(FALSE)`).
    fn send_sas(&self) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "SendSAS (Ctrl+Alt+Del) is only supported on Windows".to_owned(),
        ))
    }
}

/// Captures the local primary display (or a logical pixel region) for AI observation and verification.
pub trait ScreenCapture: Send + Sync + std::fmt::Debug {
    fn capture_screen(
        &self,
        req: &ScreenCaptureRequest,
    ) -> Result<CapturedScreen, PlatformError>;
}

/// Lazy universal clipboard backend (metadata inspection + on-demand byte read/write).
pub trait ClipboardBackend: Send + Sync + std::fmt::Debug {
    fn read_local_meta(&self) -> Result<Option<LocalClipboardMeta>, PlatformError>;
    fn read_local_bytes(&self, mime_type: &str) -> Result<Vec<u8>, PlatformError>;
    fn advertise_remote_lazy(&self, offer: &PayloadOffer) -> Result<(), PlatformError>;
    fn write_local_bytes(&self, mime_type: &str, bytes: &[u8]) -> Result<(), PlatformError>;

    /// Writes plain text to the local clipboard with an optional OS sensitive/transient hint
    /// so third-party clipboard history managers avoid archiving one-time passcodes.
    fn write_local_text(&self, text: &str, sensitive: bool) -> Result<(), PlatformError> {
        let _ = sensitive;
        self.write_local_bytes("text/plain", text.as_bytes())
    }

    /// Writes a remote clipboard payload along with its authenticated source device ID, offer ID,
    /// sensitivity flag, and whether it arrived from automatic sync (`true`) or manual pull (`false`).
    fn write_remote_clipboard(
        &self,
        source: &DeviceId,
        offer_id: PayloadId,
        mime_type: &str,
        bytes: &[u8],
        sensitive: bool,
        auto_sync: bool,
    ) -> Result<(), PlatformError> {
        let _ = (source, offer_id, auto_sync);
        if sensitive && mime_type == "text/plain" {
            let text = std::str::from_utf8(bytes)
                .map_err(|e| PlatformError::Clipboard(format!("invalid utf8: {e}")))?;
            self.write_local_text(text, true)
        } else {
            self.write_local_bytes(mime_type, bytes)
        }
    }
}

/// Transparent screen-edge file-drop catcher backing the Spatial Shelf.
pub trait EdgeCatcher: Send + Sync + std::fmt::Debug {
    fn set_active_edge(
        &self,
        edge: Option<Edge>,
        shelf_item_count: usize,
    ) -> Result<(), PlatformError>;
}

/// Ready-to-run collection of OS backends and their unified event receiver.
pub struct PlatformBundle {
    pub capture: Arc<dyn InputCapture>,
    pub injector: Arc<dyn InputInjector>,
    pub clipboard: Arc<dyn ClipboardBackend>,
    pub edge_catcher: Arc<dyn EdgeCatcher>,
    pub screen_capture: Arc<dyn ScreenCapture>,
    pub events: Receiver<PlatformEvent>,
}

impl std::fmt::Debug for PlatformBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformBundle")
            .field("capture", &self.capture)
            .field("injector", &self.injector)
            .field("clipboard", &self.clipboard)
            .field("edge_catcher", &self.edge_catcher)
            .field("screen_capture", &self.screen_capture)
            .finish_non_exhaustive()
    }
}
