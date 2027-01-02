use std::{
    path::PathBuf,
    sync::{Arc, mpsc::Receiver},
    time::Duration,
};

use unbezel_proto::{
    AgentUiAction, ButtonState, CapturedScreen, DeviceId, Edge, KeyCode, KeyState, MouseButton,
    PayloadId, PayloadOffer, RemoteCommandRequest, RemoteCommandResult, ScreenCaptureRequest,
    UiTreeRequest, UiTreeResponse,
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

    /// Returns `true` when this platform exposes a readable OS drag-and-drop pasteboard
    /// (`NSPasteboardNameDrag` on macOS) rather than relying on Windows OLE drag heuristics.
    fn supports_drag_pasteboard(&self) -> bool {
        cfg!(target_os = "macos")
    }

    /// Read the native drag pasteboard only from the runtime, never the input hook.
    fn drag_pasteboard_token(&self) -> Option<u64> {
        crate::os_drag_pasteboard_token()
    }

    /// Invalidates any cached drag-pasteboard snapshot at a gesture boundary so a delayed async
    /// refresh cannot reuse a pre-gesture token as the baseline for the next gesture.
    fn invalidate_drag_pasteboard_baseline(&self) {
        crate::os_invalidate_drag_pasteboard_baseline();
    }

    /// Synchronously refreshes the drag-pasteboard token on one-shot handoff boundaries
    /// (`return_drag`), avoiding stalls on high-frequency pointer events while still observing
    /// immediate drags at screen edges.
    fn refresh_drag_pasteboard_token(&self) -> Option<u64> {
        self.drag_pasteboard_token()
    }

    /// Atomically checks that the drag pasteboard advanced past `baseline`, carries files, and
    /// reads the dragged file paths in one synchronized snapshot.
    fn read_drag_if_changed(&self, baseline: u64) -> Option<(u64, Vec<std::path::PathBuf>)> {
        let token = self.refresh_drag_pasteboard_token()?;
        if token == baseline || !self.drag_has_files() {
            return None;
        }
        let paths = self.drag_paths();
        (!paths.is_empty()).then_some((token, paths))
    }

    /// Called only after a verified, fresh system drag on a handoff boundary.
    fn drag_paths(&self) -> Vec<std::path::PathBuf> {
        crate::file_drag::read_drag()
    }

    fn start_peer_drag(
        &self,
        entries: Vec<(std::path::PathBuf, bool)>,
        prepare: crate::PrepareDroppedFile,
        control: crate::DragControl,
        local_mouse: bool,
    ) -> Result<(), PlatformError> {
        crate::file_drag::start(entries, prepare, control, local_mouse)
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

/// Describes whether the platform delegates remote command execution to a custom host bridge
/// (such as Android built-in Enhanced Mode) instead of desktop `/bin/sh` / PowerShell.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CustomCommandSupport {
    /// Use the default platform behavior (desktop native shell; unsupported on mobile).
    #[default]
    Default,
    /// Host bridge supports executing remote commands right now (e.g., Android Enhanced daemon ready).
    Available,
    /// Host supports an optional enhanced shell mode, but it is currently inactive/ungranted.
    Unavailable(String),
}

/// Synthetic input injection on the receiving OS.
pub trait InputInjector: Send + Sync + std::fmt::Debug {
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError>;
    fn warp_absolute(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError>;
    fn scroll(&self, dx: f32, dy: f32) -> Result<(), PlatformError>;
    fn key(&self, code: KeyCode, state: KeyState) -> Result<(), PlatformError>;
    fn mouse_button(&self, button: MouseButton, state: ButtonState) -> Result<(), PlatformError>;
    /// Atomically positions the cursor at `(x_px, y_px)` and injects a mouse button transition.
    fn mouse_button_at(
        &self,
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        state: ButtonState,
    ) -> Result<(), PlatformError> {
        self.warp_absolute(x_px, y_px)?;
        self.mouse_button(button, state)
    }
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

    /// Executes a semantic UI / device action (node click/text/scroll, global action, app launch, pinch).
    fn perform_ui_action(&self, _action: &AgentUiAction) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "semantic UI actions are not implemented on this platform".to_owned(),
        ))
    }

    /// Captures the active UI accessibility node hierarchy (e.g., Android `AccessibilityService`).
    fn dump_ui_tree(&self, _req: &UiTreeRequest) -> Result<UiTreeResponse, PlatformError> {
        Err(PlatformError::Unsupported(
            "UI accessibility tree inspection is not implemented on this platform".to_owned(),
        ))
    }

    /// Reports whether this platform provides a custom remote shell executor (e.g., Android Enhanced Mode).
    fn custom_command_support(&self) -> CustomCommandSupport {
        CustomCommandSupport::Default
    }

    /// Executes a remote command via the custom host shell executor (e.g., Android Enhanced daemon UID 2000).
    fn exec_custom_command(
        &self,
        _req: &RemoteCommandRequest,
    ) -> Result<RemoteCommandResult, PlatformError> {
        Err(PlatformError::Unsupported(
            "custom remote command executor is not implemented on this platform".to_owned(),
        ))
    }
}

/// Hardware video codec produced by an external pre-encoded screen stream (e.g. Android `MediaCodec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EncodedVideoCodec {
    H264,
    Hevc,
}

/// Requested stream parameters for [`ScreenCapture::start_encoded_video_stream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodedVideoStreamConfig {
    pub codec: EncodedVideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
}

/// One pre-encoded Annex-B H.264/HEVC access unit delivered by an external hardware capture stream.
#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub codec: EncodedVideoCodec,
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub annex_b: Vec<u8>,
}

/// Hardware encoder and display-mirror metadata reported by an external pre-encoded video stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncodedVideoStreamInfo {
    /// Concrete hardware encoder component name (e.g. `"c2.qti.avc.encoder"`).
    pub encoder_name: String,
    /// Display mirroring backend used (e.g. `"display_manager"` or `"surface_control"`).
    pub mirror_backend: String,
    /// `true` when low-latency `MediaFormat` flags (`KEY_LOW_LATENCY` / `KEY_LATENCY=0`) were accepted.
    pub low_latency_active: bool,
    /// Time in milliseconds spent configuring and starting `MediaCodec` inside the daemon.
    pub codec_setup_ms: u64,
    /// Time in milliseconds spent creating the mirrored `VirtualDisplay` / `SurfaceControl` inside the daemon.
    pub mirror_setup_ms: u64,
}

/// Active handle to a continuous external pre-encoded hardware video stream.
pub trait EncodedVideoStreamHandle: Send + std::fmt::Debug {
    /// Actual codec negotiated by the platform hardware encoder.
    fn negotiated_codec(&self) -> EncodedVideoCodec;
    /// Actual `(width, height)` encoded by the platform hardware encoder.
    fn negotiated_dimensions(&self) -> (u32, u32);
    /// Optional encoder / mirror diagnostics metadata negotiated during startup.
    fn stream_info(&self) -> Option<EncodedVideoStreamInfo> {
        None
    }
    /// Blocks up to `timeout` for the next Annex-B access unit. Returns `Ok(None)` on timeout.
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<EncodedVideoFrame>, PlatformError>;
    /// Requests an immediate IDR keyframe (with SPS/PPS parameter sets prepended).
    fn request_keyframe(&self);
    /// Dynamically updates target average encoder bitrate in bits per second.
    fn set_bitrate(&self, bitrate_bps: u32);
    /// Stops capture and releases OS `VirtualDisplay` / hardware encoder resources.
    fn stop(&mut self);
}

/// Captures the local primary display (or a logical pixel region) for AI observation and verification.
pub trait ScreenCapture: Send + Sync + std::fmt::Debug {
    fn capture_screen(
        &self,
        req: &ScreenCaptureRequest,
    ) -> Result<CapturedScreen, PlatformError>;

    /// Returns `true` when this host currently provides a zero-popup hardware pre-encoded video
    /// stream (e.g. Android built-in Enhanced Mode `MediaCodec` daemon).
    fn supports_encoded_video_stream(&self) -> bool {
        false
    }

    /// Starts a zero-copy external hardware video stream delivering Annex-B H.264/HEVC access units.
    fn start_encoded_video_stream(
        &self,
        _config: EncodedVideoStreamConfig,
    ) -> Result<Box<dyn EncodedVideoStreamHandle>, PlatformError> {
        Err(PlatformError::Unsupported(
            "platform does not provide an external encoded video stream".to_owned(),
        ))
    }
}

/// Completion of a native file URL request. Only a deferred paste needs a second gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilePasteOutcome {
    Delivered,
    ReadyToPaste,
    Replaced,
    Saved,
    Partial,
    Cancelled,
    Failed,
}

/// Exactly one of cancellation and publishing verified paths may win.
#[derive(Debug, Default)]
pub struct FilePasteControl {
    claimed: std::sync::atomic::AtomicBool,
    result: std::sync::OnceLock<FilePasteOutcome>,
}

impl FilePasteControl {
    pub fn get(&self) -> Option<&FilePasteOutcome> {
        self.result.get()
    }

    pub fn can_cancel(&self) -> bool {
        !self.claimed.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn cancel(&self) -> bool {
        self.set(FilePasteOutcome::Cancelled).is_ok()
    }

    pub fn cancelled(&self) -> bool {
        self.get() == Some(&FilePasteOutcome::Cancelled)
    }

    pub fn set(&self, value: FilePasteOutcome) -> Result<(), FilePasteOutcome> {
        self.finish_with(|| value).ok_or(value)
    }

    pub(crate) fn finish_with(&self, publish: impl FnOnce() -> FilePasteOutcome) -> Option<()> {
        if self.claimed.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return None;
        }
        self.result.set(publish()).ok()
    }
}

pub type FilePasteResult = Arc<FilePasteControl>;

/// Lazy universal clipboard backend (metadata inspection + on-demand byte read/write).
pub trait ClipboardBackend: Send + Sync + std::fmt::Debug {
    /// Native change token, independent of text/image echo suppression.
    fn file_clipboard_sequence(&self) -> Option<u64> {
        None
    }

    /// Only real local file copies. Never parse plain text as a path.
    fn read_local_files(&self) -> Result<Vec<std::path::PathBuf>, PlatformError> {
        Ok(Vec::new())
    }

    /// Entries are relative, in parent-first order. Resolve contents on OS demand.
    fn install_file_clipboard(
        &self,
        _entries: &[(std::path::PathBuf, bool)],
        _prepare: crate::PrepareDroppedFile,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("file clipboard".into()))
    }

    /// Track the first materialization of the batch, including native clipboard handoff.
    fn install_tracked_file_clipboard(
        self: Arc<Self>,
        entries: &[(PathBuf, bool)],
        prepare: crate::PrepareDroppedFile,
        outcome: FilePasteResult,
    ) -> Result<(), PlatformError> {
        self.install_file_clipboard(
            entries,
            Arc::new(move |path| {
                let result = prepare(path);
                let _ = outcome.set(if result.is_ok() {
                    FilePasteOutcome::Delivered
                } else {
                    FilePasteOutcome::Failed
                });
                if outcome.cancelled() {
                    return Err("已取消粘贴".into());
                }
                result
            }),
        )
    }

    fn read_local_meta(&self) -> Result<Option<LocalClipboardMeta>, PlatformError>;

    /// Lightweight OS clipboard sequence probe that avoids decoding heavy image/text payloads.
    /// Returns `None` when unsupported or when the current OS clipboard matches a remote-originated
    /// write suppressed for echo prevention.
    fn local_clipboard_sequence(&self) -> Option<u64> {
        None
    }

    /// Reads the current local user-originated clipboard metadata regardless of whether
    /// `read_local_meta()` already polled the same OS sequence token. Still returns `Ok(None)`
    /// when the clipboard is empty, unsupported, or holds a remote-originated write suppressed
    /// for echo prevention.
    fn read_current_local_meta(&self) -> Result<Option<LocalClipboardMeta>, PlatformError> {
        self.read_local_meta()
    }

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
