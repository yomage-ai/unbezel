use std::{
    path::PathBuf,
    sync::{Arc, mpsc::Receiver},
};

use unbezel_proto::{
    ButtonState, CapturedScreen, Edge, KeyCode, KeyState, MouseButton, PayloadOffer,
    ScreenCaptureRequest,
};

use crate::{error::PlatformError, latency::HookLatencySnapshot};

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
        mime_types: Vec<String>,
        total_bytes: u64,
    },
    EdgeFilesDropped {
        edge: Edge,
        paths: Vec<PathBuf>,
        now_ms: u64,
    },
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
    fn release_and_warp(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError>;
    fn hook_latency_snapshot(&self) -> HookLatencySnapshot;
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
