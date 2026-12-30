//! Shared `unbezel-platform` bridge for mobile hosts (Android JNI & iOS C-ABI).
//!
//! Unifies pointer/key/button state tracking, local clipboard cache, and synchronous
//! screenshot completion channels behind a single `MobileHostSink` trait.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use unbezel_core::{LockRank, OrderedMutex};

use unbezel_platform::{
    ClipboardBackend, CustomCommandSupport, EdgeCatcher, EncodedVideoStreamConfig,
    EncodedVideoStreamHandle, HookLatencySnapshot, InputCapture, InputInjector, LocalClipboardMeta,
    PlatformBundle, PlatformError, PlatformEvent, ScreenCapture,
};
use unbezel_proto::{
    AgentUiAction, ButtonState, CapturedScreen, DeviceId, DisplaySpec, Edge, KeyCode, KeyState,
    MouseButton, PayloadId, PayloadOffer, RemoteCommandRequest, RemoteCommandResult,
    ScreenCaptureRequest, UiTreeRequest, UiTreeResponse,
};

type ShotReplyTx = mpsc::SyncSender<Result<(u32, u32, Vec<u8>), String>>;
type UiTreeReplyTx = mpsc::SyncSender<Result<UiTreeResponse, String>>;
type UiActionReplyTx = mpsc::SyncSender<Result<(), String>>;
type CommandReplyTx = mpsc::SyncSender<Result<RemoteCommandResult, String>>;
type ClipboardWriteHook = Arc<dyn Fn(&str, bool, bool) + Send + Sync>;

/// Process-wide monotonically increasing async request ID so late completions from
/// an earlier engine generation can never collide with a replacement bridge.
static NEXT_SHOT_ID: AtomicU64 = AtomicU64::new(1);

struct PendingMap<T> {
    closed: bool,
    map: HashMap<u64, mpsc::SyncSender<T>>,
}

impl<T> Default for PendingMap<T> {
    fn default() -> Self {
        Self {
            closed: false,
            map: HashMap::new(),
        }
    }
}

type PendingShots = PendingMap<Result<(u32, u32, Vec<u8>), String>>;

/// Static platform options differentiating Android and iOS bridge capabilities.
#[derive(Debug, Clone, Copy)]
pub struct MobileBridgeConfig {
    pub platform_label: &'static str,
    pub log_lazy_clipboard_offer: bool,
    pub screenshot_timeout_message: &'static str,
}

/// Host callbacks implemented once by Android (JNI) and once by iOS (C-ABI).
pub trait MobileHostSink: Send + Sync + std::fmt::Debug {
    fn on_ui_event(&self, payload: &serde_json::Value);
    fn on_log(&self, level: &str, message: &str);
    fn on_clipboard_write(
        &self,
        source: Option<&str>,
        offer_id: Option<u64>,
        text: &str,
        sensitive: bool,
        auto_sync: bool,
    );
    fn on_screenshot_request(&self, request_id: u64, max_width: u32);

    fn on_pointer_move(&self, _x_px: f32, _y_px: f32, _visible: bool) {}
    fn on_mouse_button(&self, _x_px: f32, _y_px: f32, _button: MouseButton, _down: bool) {}
    fn on_scroll(&self, _x_px: f32, _y_px: f32, _dx: f32, _dy: f32) {}
    fn on_key(&self, _code: KeyCode, _down: bool) {}
    fn on_type_text(&self, _text: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "platform sandbox does not allow system-wide keyboard injection".to_owned(),
        ))
    }
    fn on_focus_lost(&self) {}

    /// Returns true on platforms that support an optional built-in enhanced shell mode (Android).
    fn supports_enhanced_shell(&self) -> bool {
        false
    }

    /// Dispatches an asynchronous UI accessibility tree capture request to the host.
    /// Returns `true` if accepted and the host will invoke `complete_ui_tree`.
    fn on_ui_tree_request(&self, _request_id: u64, _max_depth: u16, _include_invisible: bool) -> bool {
        false
    }

    /// Dispatches an asynchronous semantic UI action JSON payload to the host.
    /// Returns `true` if accepted and the host will invoke `complete_ui_action`.
    fn on_ui_action_request(&self, _request_id: u64, _action_json: &str) -> bool {
        false
    }

    /// Dispatches an asynchronous enhanced-mode shell command request JSON payload to the host.
    /// Returns `true` if accepted and the host will invoke `complete_command_exec`.
    fn on_command_exec_request(&self, _request_id: u64, _request_json: &str) -> bool {
        false
    }

    /// Returns `true` when this host can serve a zero-popup hardware pre-encoded video stream
    /// (e.g. Android Enhanced Mode `UnbezelShellDaemon` `MediaCodec` H.264/HEVC stream).
    fn supports_encoded_video_stream(&self) -> bool {
        false
    }

    /// Starts a continuous external hardware-encoded video stream from the host daemon.
    fn start_encoded_video_stream(
        &self,
        _config: EncodedVideoStreamConfig,
    ) -> Result<Box<dyn EncodedVideoStreamHandle>, PlatformError> {
        Err(PlatformError::Unsupported(
            "host does not provide an external encoded video stream".to_owned(),
        ))
    }

    /// Lightweight notification fired directly when a new decoded binary RGBA8 USP frame lands
    /// in `MobileEngine::latest_usp_frame()`. Hosts should pull the pixels via direct FFI buffer
    /// copy instead of passing frames through JSON callbacks.
    fn on_usp_frame_ready(
        &self,
        _session_id: u64,
        _frame_id: u32,
        _width: u32,
        _height: u32,
        _logical_width: u32,
        _logical_height: u32,
    ) {
    }
}

/// Suppression window for platform clipboard callbacks echoing back text just written by Unbezel.
const REMOTE_CLIPBOARD_ECHO_WINDOW: Duration = Duration::from_secs(3);

#[derive(Debug, Default)]
struct MobileClipboardCache {
    sequence: u64,
    text: String,
    written_by_unbezel: bool,
    written_at: Option<Instant>,
}

/// Shared mobile bridge implementing all `unbezel-platform` traits.
pub struct MobilePlatformBridge {
    sink: Arc<dyn MobileHostSink>,
    config: MobileBridgeConfig,
    display: OrderedMutex<DisplaySpec>,
    locked: AtomicBool,
    enhanced_mode_ready: AtomicBool,
    cursor: OrderedMutex<(f32, f32)>,
    held_keys: OrderedMutex<Vec<KeyCode>>,
    held_buttons: OrderedMutex<Vec<MouseButton>>,
    clipboard: OrderedMutex<MobileClipboardCache>,
    pending_shots: OrderedMutex<PendingShots>,
    pending_ui_trees: OrderedMutex<PendingMap<Result<UiTreeResponse, String>>>,
    pending_ui_actions: OrderedMutex<PendingMap<Result<(), String>>>,
    pending_commands: OrderedMutex<PendingMap<Result<RemoteCommandResult, String>>>,
    clipboard_hook: OrderedMutex<Option<ClipboardWriteHook>>,
}

impl std::fmt::Debug for MobilePlatformBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MobilePlatformBridge")
            .field("platform", &self.config.platform_label)
            .field("display", &self.display)
            .finish_non_exhaustive()
    }
}

impl MobilePlatformBridge {
    pub fn new(
        sink: Arc<dyn MobileHostSink>,
        config: MobileBridgeConfig,
        display: DisplaySpec,
    ) -> (Arc<Self>, PlatformBundle) {
        let (_tx, rx) = mpsc::sync_channel::<PlatformEvent>(256);
        let cx = (display.pixel_width as f32) * 0.5;
        let cy = (display.pixel_height as f32) * 0.5;
        let bridge = Arc::new(Self {
            sink,
            config,
            display: OrderedMutex::new(
                display,
                LockRank::MOBILE_BRIDGE_DISPLAY,
                "MobilePlatformBridge::display",
            ),
            locked: AtomicBool::new(false),
            enhanced_mode_ready: AtomicBool::new(false),
            cursor: OrderedMutex::new(
                (cx, cy),
                LockRank::MOBILE_BRIDGE,
                "MobilePlatformBridge::cursor",
            ),
            held_keys: OrderedMutex::new(
                Vec::with_capacity(8),
                LockRank::MOBILE_BRIDGE,
                "MobilePlatformBridge::held_keys",
            ),
            held_buttons: OrderedMutex::new(
                Vec::with_capacity(4),
                LockRank::MOBILE_BRIDGE,
                "MobilePlatformBridge::held_buttons",
            ),
            clipboard: OrderedMutex::new(
                MobileClipboardCache::default(),
                LockRank::MOBILE_BRIDGE,
                "MobilePlatformBridge::clipboard",
            ),
            pending_shots: OrderedMutex::new(
                PendingShots::default(),
                LockRank::MOBILE_BRIDGE,
                "MobilePlatformBridge::pending_shots",
            ),
            pending_ui_trees: OrderedMutex::new(
                PendingMap::default(),
                LockRank::MOBILE_BRIDGE,
                "MobilePlatformBridge::pending_ui_trees",
            ),
            pending_ui_actions: OrderedMutex::new(
                PendingMap::default(),
                LockRank::MOBILE_BRIDGE,
                "MobilePlatformBridge::pending_ui_actions",
            ),
            pending_commands: OrderedMutex::new(
                PendingMap::default(),
                LockRank::MOBILE_BRIDGE,
                "MobilePlatformBridge::pending_commands",
            ),
            clipboard_hook: OrderedMutex::new(
                None,
                LockRank::MOBILE_BRIDGE,
                "MobilePlatformBridge::clipboard_hook",
            ),
        });
        let bundle = PlatformBundle {
            capture: bridge.clone(),
            injector: bridge.clone(),
            clipboard: bridge.clone(),
            edge_catcher: bridge.clone(),
            screen_capture: bridge.clone(),
            events: rx,
        };
        (bridge, bundle)
    }

    fn clamp_to_screen(&self, x: f32, y: f32) -> (f32, f32) {
        let display = *self.display.lock().expect("display lock");
        (
            x.clamp(0.0, display.pixel_width.saturating_sub(1) as f32),
            y.clamp(0.0, display.pixel_height.saturating_sub(1) as f32),
        )
    }

    pub fn set_clipboard_write_hook(&self, hook: ClipboardWriteHook) {
        *self.clipboard_hook.lock().expect("clipboard hook lock") = Some(hook);
    }

    pub fn clear_clipboard_write_hook(&self) {
        *self.clipboard_hook.lock().expect("clipboard hook lock") = None;
    }

    pub fn set_enhanced_mode_ready(&self, ready: bool) {
        self.enhanced_mode_ready.store(ready, Ordering::Release);
    }

    pub fn cancel_pending_screenshots(&self) {
        let pending_shots: Vec<ShotReplyTx> = {
            let mut guard = self.pending_shots.lock().expect("shots lock");
            guard.closed = true;
            guard.map.drain().map(|(_, tx)| tx).collect()
        };
        for tx in pending_shots {
            let _ = tx.send(Err("engine stopped".to_owned()));
        }
        let pending_trees: Vec<UiTreeReplyTx> = {
            let mut guard = self.pending_ui_trees.lock().expect("ui trees lock");
            guard.closed = true;
            guard.map.drain().map(|(_, tx)| tx).collect()
        };
        for tx in pending_trees {
            let _ = tx.send(Err("engine stopped".to_owned()));
        }
        let pending_actions: Vec<UiActionReplyTx> = {
            let mut guard = self.pending_ui_actions.lock().expect("ui actions lock");
            guard.closed = true;
            guard.map.drain().map(|(_, tx)| tx).collect()
        };
        for tx in pending_actions {
            let _ = tx.send(Err("engine stopped".to_owned()));
        }
        let pending_cmds: Vec<CommandReplyTx> = {
            let mut guard = self.pending_commands.lock().expect("commands lock");
            guard.closed = true;
            guard.map.drain().map(|(_, tx)| tx).collect()
        };
        for tx in pending_cmds {
            let _ = tx.send(Err("engine stopped".to_owned()));
        }
    }

    pub fn emit_ui_event(&self, payload: &serde_json::Value) {
        self.sink.on_ui_event(payload);
    }

    pub fn emit_log(&self, level: &str, message: &str) {
        self.sink.on_log(level, message);
    }

    pub fn update_local_clipboard(&self, text: String) -> u64 {
        let mut guard = self.clipboard.lock().expect("clipboard lock");
        guard.sequence = guard.sequence.saturating_add(1);
        guard.text = text;
        guard.written_by_unbezel = false;
        guard.written_at = None;
        guard.sequence
    }

    /// Updates the local clipboard cache for an outgoing publish while suppressing rapid automatic
    /// echo-backs of identical text that Unbezel just materialized from a remote peer or local
    /// sensitive write. Explicit manual pushes (`manual = true`) always bypass echo suppression.
    pub fn update_local_clipboard_for_publish(
        &self,
        text: String,
        manual: bool,
        now: Instant,
    ) -> Option<u64> {
        let mut guard = self.clipboard.lock().expect("clipboard lock");
        if !manual
            && guard.written_by_unbezel
            && guard.text == text
            && guard
                .written_at
                .is_some_and(|at| now.saturating_duration_since(at) < REMOTE_CLIPBOARD_ECHO_WINDOW)
        {
            return None;
        }
        guard.sequence = guard.sequence.saturating_add(1);
        guard.text = text;
        guard.written_by_unbezel = false;
        guard.written_at = None;
        Some(guard.sequence)
    }

    fn record_unbezel_clipboard_write(&self, text: String, now: Instant) -> u64 {
        let mut guard = self.clipboard.lock().expect("clipboard lock");
        guard.sequence = guard.sequence.saturating_add(1);
        guard.text = text;
        guard.written_by_unbezel = true;
        guard.written_at = Some(now);
        guard.sequence
    }

    pub fn complete_screenshot(
        &self,
        request_id: u64,
        result: Result<(u32, u32, Vec<u8>), String>,
    ) {
        if let Some(tx) = self
            .pending_shots
            .lock()
            .expect("shots lock")
            .map
            .remove(&request_id)
        {
            let _ = tx.send(result);
        }
    }

    pub fn complete_ui_tree(&self, request_id: u64, result: Result<UiTreeResponse, String>) {
        if let Some(tx) = self
            .pending_ui_trees
            .lock()
            .expect("ui trees lock")
            .map
            .remove(&request_id)
        {
            let _ = tx.send(result);
        }
    }

    pub fn complete_ui_action(&self, request_id: u64, result: Result<(), String>) {
        if let Some(tx) = self
            .pending_ui_actions
            .lock()
            .expect("ui actions lock")
            .map
            .remove(&request_id)
        {
            let _ = tx.send(result);
        }
    }

    pub fn complete_command_exec(
        &self,
        request_id: u64,
        result: Result<RemoteCommandResult, String>,
    ) {
        if let Some(tx) = self
            .pending_commands
            .lock()
            .expect("commands lock")
            .map
            .remove(&request_id)
        {
            let _ = tx.send(result);
        }
    }

    fn dispatch_clipboard_write(
        &self,
        source: Option<&str>,
        offer_id: Option<u64>,
        text: &str,
        sensitive: bool,
        auto_sync: bool,
    ) {
        let _ = self.record_unbezel_clipboard_write(text.to_owned(), Instant::now());
        if let Some(hook) = self.clipboard_hook.lock().expect("clipboard hook lock").clone() {
            hook(text, sensitive, auto_sync);
        }
        self.sink
            .on_clipboard_write(source, offer_id, text, sensitive, auto_sync);
    }
}

impl InputCapture for MobilePlatformBridge {
    fn set_capture_locked(&self, locked: bool) -> Result<(), PlatformError> {
        self.locked.store(locked, Ordering::Release);
        Ok(())
    }

    fn release_and_warp(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        self.locked.store(false, Ordering::Release);
        *self.cursor.lock().expect("cursor lock") = (x_px, y_px);
        Ok(())
    }

    fn hook_latency_snapshot(&self) -> HookLatencySnapshot {
        HookLatencySnapshot::default()
    }
}

impl InputInjector for MobilePlatformBridge {
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let (nx, ny) = {
            let mut guard = self.cursor.lock().expect("cursor lock");
            *guard = self.clamp_to_screen(guard.0 + dx, guard.1 + dy);
            *guard
        };
        self.sink.on_pointer_move(nx, ny, true);
        Ok(())
    }

    fn warp_absolute(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        let (nx, ny) = self.clamp_to_screen(x_px, y_px);
        *self.cursor.lock().expect("cursor lock") = (nx, ny);
        self.sink.on_pointer_move(nx, ny, true);
        Ok(())
    }

    fn scroll(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let (x, y) = *self.cursor.lock().expect("cursor lock");
        self.sink.on_scroll(x, y, dx, dy);
        Ok(())
    }

    fn key(&self, code: KeyCode, state: KeyState) -> Result<(), PlatformError> {
        {
            let mut guard = self.held_keys.lock().expect("keys lock");
            match state {
                KeyState::Down => {
                    if !guard.contains(&code) {
                        guard.push(code);
                    }
                }
                KeyState::Up => guard.retain(|k| *k != code),
            }
        }
        self.sink.on_key(code, state == KeyState::Down);
        Ok(())
    }

    fn mouse_button(&self, button: MouseButton, state: ButtonState) -> Result<(), PlatformError> {
        let (x, y) = *self.cursor.lock().expect("cursor lock");
        {
            let mut guard = self.held_buttons.lock().expect("buttons lock");
            match state {
                ButtonState::Down => {
                    if !guard.contains(&button) {
                        guard.push(button);
                    }
                }
                ButtonState::Up => guard.retain(|b| *b != button),
            }
        }
        self.sink
            .on_mouse_button(x, y, button, state == ButtonState::Down);
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), PlatformError> {
        self.sink.on_type_text(text)
    }

    /// The controlling desktop clamps its pointer to the new metrics the same way.
    fn update_display_bounds(&self, display: DisplaySpec) {
        *self.display.lock().expect("display lock") = display;
        let mut cursor = self.cursor.lock().expect("cursor lock");
        *cursor = self.clamp_to_screen(cursor.0, cursor.1);
    }

    fn release_all(&self) -> Result<(), PlatformError> {
        self.held_keys.lock().expect("keys lock").clear();
        self.held_buttons.lock().expect("buttons lock").clear();
        self.sink.on_focus_lost();
        Ok(())
    }

    fn cursor_position(&self) -> (f32, f32) {
        *self.cursor.lock().expect("cursor lock")
    }

    fn held_keys(&self) -> Vec<KeyCode> {
        self.held_keys.lock().expect("keys lock").clone()
    }

    fn held_buttons(&self) -> Vec<MouseButton> {
        self.held_buttons.lock().expect("buttons lock").clone()
    }

    fn perform_ui_action(&self, action: &AgentUiAction) -> Result<(), PlatformError> {
        let action_json = serialize_ui_action_for_host(action);
        let internal_id = NEXT_SHOT_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut guard = self.pending_ui_actions.lock().expect("ui actions lock");
            if guard.closed {
                return Err(PlatformError::Os("engine stopped".to_owned()));
            }
            guard.map.insert(internal_id, tx);
        }
        if !self.sink.on_ui_action_request(internal_id, &action_json) {
            self.pending_ui_actions
                .lock()
                .expect("ui actions lock")
                .map
                .remove(&internal_id);
            return Err(PlatformError::Unsupported(format!(
                "{} host does not implement semantic UI actions",
                self.config.platform_label
            )));
        }
        let recv = rx.recv_timeout(Duration::from_secs(10));
        self.pending_ui_actions
            .lock()
            .expect("ui actions lock")
            .map
            .remove(&internal_id);
        match recv {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(PlatformError::Os(err)),
            Err(_) => Err(PlatformError::Os(format!(
                "{} UI action timed out after 10s",
                self.config.platform_label
            ))),
        }
    }

    fn dump_ui_tree(&self, req: &UiTreeRequest) -> Result<UiTreeResponse, PlatformError> {
        let internal_id = NEXT_SHOT_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut guard = self.pending_ui_trees.lock().expect("ui trees lock");
            if guard.closed {
                return Err(PlatformError::Os("engine stopped".to_owned()));
            }
            guard.map.insert(internal_id, tx);
        }
        let max_depth = req.max_depth.unwrap_or(12).clamp(1, 32);
        if !self
            .sink
            .on_ui_tree_request(internal_id, max_depth, req.include_invisible)
        {
            self.pending_ui_trees
                .lock()
                .expect("ui trees lock")
                .map
                .remove(&internal_id);
            return Err(PlatformError::Unsupported(format!(
                "{} host does not implement UI accessibility tree inspection",
                self.config.platform_label
            )));
        }
        let recv = rx.recv_timeout(Duration::from_secs(10));
        self.pending_ui_trees
            .lock()
            .expect("ui trees lock")
            .map
            .remove(&internal_id);
        match recv {
            Ok(Ok(mut resp)) => {
                resp.request_id = req.request_id;
                Ok(resp)
            }
            Ok(Err(err)) => Err(PlatformError::Os(err)),
            Err(_) => Err(PlatformError::Os(format!(
                "{} UI tree capture timed out after 10s",
                self.config.platform_label
            ))),
        }
    }

    fn custom_command_support(&self) -> CustomCommandSupport {
        if !self.sink.supports_enhanced_shell() {
            return CustomCommandSupport::Default;
        }
        if self.enhanced_mode_ready.load(Ordering::Acquire) {
            CustomCommandSupport::Available
        } else {
            CustomCommandSupport::Unavailable(
                "Android Enhanced Mode is not active; enable and start Enhanced Mode in Unbezel Settings"
                    .to_owned(),
            )
        }
    }

    fn exec_custom_command(
        &self,
        req: &RemoteCommandRequest,
    ) -> Result<RemoteCommandResult, PlatformError> {
        if !self.enhanced_mode_ready.load(Ordering::Acquire) {
            return Err(PlatformError::Os(
                "Android Enhanced Mode daemon is not ready".to_owned(),
            ));
        }
        let req_json = serde_json::to_string(req)
            .map_err(|e| PlatformError::Os(format!("serialize command request failed: {e}")))?;
        let internal_id = NEXT_SHOT_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut guard = self.pending_commands.lock().expect("commands lock");
            if guard.closed {
                return Err(PlatformError::Os("engine stopped".to_owned()));
            }
            guard.map.insert(internal_id, tx);
        }
        if !self.sink.on_command_exec_request(internal_id, &req_json) {
            self.pending_commands
                .lock()
                .expect("commands lock")
                .map
                .remove(&internal_id);
            return Err(PlatformError::Unsupported(format!(
                "{} host does not implement enhanced shell execution",
                self.config.platform_label
            )));
        }
        let wait_ms = if req.timeout_ms == 0 {
            35_000
        } else {
            req.timeout_ms.saturating_add(10_000).clamp(15_000, 315_000)
        };
        let recv = rx.recv_timeout(Duration::from_millis(wait_ms));
        self.pending_commands
            .lock()
            .expect("commands lock")
            .map
            .remove(&internal_id);
        match recv {
            Ok(Ok(mut resp)) => {
                resp.request_id = req.request_id;
                Ok(resp)
            }
            Ok(Err(err)) => Err(PlatformError::Os(err)),
            Err(_) => Err(PlatformError::Os(format!(
                "{} enhanced shell command timed out",
                self.config.platform_label
            ))),
        }
    }
}

impl ClipboardBackend for MobilePlatformBridge {
    fn read_local_meta(&self) -> Result<Option<LocalClipboardMeta>, PlatformError> {
        let guard = self.clipboard.lock().expect("clipboard lock");
        if guard.sequence == 0 || guard.text.is_empty() {
            return Ok(None);
        }
        Ok(Some(LocalClipboardMeta {
            sequence: guard.sequence,
            mime_types: vec!["text/plain".to_owned()],
            total_bytes: guard.text.len() as u64,
        }))
    }

    fn read_local_bytes(&self, mime_type: &str) -> Result<Vec<u8>, PlatformError> {
        if mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "{} clipboard bridge supports text/plain (got {mime_type})",
                self.config.platform_label
            )));
        }
        Ok(self
            .clipboard
            .lock()
            .expect("clipboard lock")
            .text
            .as_bytes()
            .to_vec())
    }

    fn advertise_remote_lazy(&self, offer: &PayloadOffer) -> Result<(), PlatformError> {
        if self.config.log_lazy_clipboard_offer {
            self.emit_log(
                "info",
                &format!(
                    "收到来自 {} 的剪贴板（{} B）",
                    offer.source, offer.total_bytes
                ),
            );
        }
        Ok(())
    }

    fn write_local_bytes(&self, mime_type: &str, bytes: &[u8]) -> Result<(), PlatformError> {
        if mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "{} clipboard bridge supports text/plain (got {mime_type})",
                self.config.platform_label
            )));
        }
        let text = String::from_utf8_lossy(bytes).into_owned();
        self.write_local_text(&text, false)
    }

    fn write_local_text(&self, text: &str, sensitive: bool) -> Result<(), PlatformError> {
        self.dispatch_clipboard_write(None, None, text, sensitive, true);
        Ok(())
    }

    fn write_remote_clipboard(
        &self,
        source: &DeviceId,
        offer_id: PayloadId,
        mime_type: &str,
        bytes: &[u8],
        sensitive: bool,
        auto_sync: bool,
    ) -> Result<(), PlatformError> {
        if mime_type != "text/plain" {
            return Err(PlatformError::Clipboard(format!(
                "{} clipboard bridge supports text/plain (got {mime_type})",
                self.config.platform_label
            )));
        }
        let text = String::from_utf8_lossy(bytes).into_owned();
        self.dispatch_clipboard_write(Some(source.as_str()), Some(offer_id.0), &text, sensitive, auto_sync);
        Ok(())
    }
}

impl EdgeCatcher for MobilePlatformBridge {
    fn set_active_edge(
        &self,
        _edge: Option<Edge>,
        _shelf_item_count: usize,
    ) -> Result<(), PlatformError> {
        Ok(())
    }
}

impl ScreenCapture for MobilePlatformBridge {
    fn capture_screen(&self, req: &ScreenCaptureRequest) -> Result<CapturedScreen, PlatformError> {
        let internal_id = NEXT_SHOT_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut guard = self.pending_shots.lock().expect("shots lock");
            if guard.closed {
                return Err(PlatformError::Os("engine stopped".to_owned()));
            }
            guard.map.insert(internal_id, tx);
        }

        self.sink
            .on_screenshot_request(internal_id, req.max_width.unwrap_or(1080));

        let recv = rx.recv_timeout(Duration::from_secs(8));
        self.pending_shots
            .lock()
            .expect("shots lock")
            .map
            .remove(&internal_id);

        match recv {
            Ok(Ok((width, height, bytes))) => {
                let display = *self.display.lock().expect("display lock");
                let scale_factor = (width as f32) / (display.pixel_width.max(1) as f32);
                Ok(CapturedScreen {
                    request_id: req.request_id,
                    width,
                    height,
                    logical_width: display.pixel_width,
                    logical_height: display.pixel_height,
                    scale_factor,
                    mime_type: "image/png".to_owned(),
                    bytes,
                })
            }
            Ok(Err(err)) => Err(PlatformError::Os(err)),
            Err(_) => Err(PlatformError::Os(
                self.config.screenshot_timeout_message.to_owned(),
            )),
        }
    }

    fn supports_encoded_video_stream(&self) -> bool {
        self.enhanced_mode_ready.load(Ordering::Acquire)
            && self.sink.supports_encoded_video_stream()
    }

    fn start_encoded_video_stream(
        &self,
        config: EncodedVideoStreamConfig,
    ) -> Result<Box<dyn EncodedVideoStreamHandle>, PlatformError> {
        if !self.enhanced_mode_ready.load(Ordering::Acquire) {
            return Err(PlatformError::Os(
                "Android Enhanced Mode daemon is not ready".to_owned(),
            ));
        }
        self.sink.start_encoded_video_stream(config)
    }
}

fn serialize_ui_action_for_host(action: &AgentUiAction) -> String {
    match action {
        AgentUiAction::ClickNode {
            view_id,
            text,
            content_desc,
            index,
        } => serde_json::json!({
            "kind": "click_node",
            "view_id": view_id,
            "text": text,
            "content_desc": content_desc,
            "index": index,
        })
        .to_string(),
        AgentUiAction::SetText {
            view_id,
            text,
            content_desc,
            value,
            index,
        } => serde_json::json!({
            "kind": "set_text",
            "view_id": view_id,
            "text": text,
            "content_desc": content_desc,
            "value": value,
            "index": index,
        })
        .to_string(),
        AgentUiAction::ScrollNode {
            view_id,
            text,
            content_desc,
            direction,
            index,
        } => serde_json::json!({
            "kind": "scroll_node",
            "view_id": view_id,
            "text": text,
            "content_desc": content_desc,
            "direction": direction,
            "index": index,
        })
        .to_string(),
        AgentUiAction::GlobalAction { action } => serde_json::json!({
            "kind": "global_action",
            "action": action,
        })
        .to_string(),
        AgentUiAction::OpenApp { package } => serde_json::json!({
            "kind": "open_app",
            "package": package,
        })
        .to_string(),
        AgentUiAction::OpenUrl { url } => serde_json::json!({
            "kind": "open_url",
            "url": url,
        })
        .to_string(),
        AgentUiAction::Pinch {
            center_x_px,
            center_y_px,
            start_distance_px,
            end_distance_px,
            duration_ms,
        } => serde_json::json!({
            "kind": "pinch",
            "center_x_px": center_x_px,
            "center_y_px": center_y_px,
            "start_distance_px": start_distance_px,
            "end_distance_px": end_distance_px,
            "duration_ms": duration_ms,
        })
        .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, atomic::AtomicUsize};

    use unbezel_proto::ImageFormat;

    use super::*;

    #[derive(Debug, Default)]
    struct CountingSink {
        shot_requests: Mutex<Vec<u64>>,
        calls: AtomicUsize,
    }

    impl MobileHostSink for CountingSink {
        fn on_ui_event(&self, _payload: &serde_json::Value) {}
        fn on_log(&self, _level: &str, _message: &str) {}
        fn on_clipboard_write(
            &self,
            _source: Option<&str>,
            _offer_id: Option<u64>,
            _text: &str,
            _sensitive: bool,
            _auto_sync: bool,
        ) {
        }
        fn on_screenshot_request(&self, request_id: u64, _max_width: u32) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.shot_requests.lock().unwrap().push(request_id);
        }
    }

    fn test_bridge(sink: Arc<CountingSink>) -> Arc<MobilePlatformBridge> {
        let (bridge, _bundle) = MobilePlatformBridge::new(
            sink,
            MobileBridgeConfig {
                platform_label: "Test",
                log_lazy_clipboard_offer: false,
                screenshot_timeout_message: "timeout",
            },
            DisplaySpec::from_diagonal_inches(1080, 2400, 6.5, 3.0),
        );
        bridge
    }

    #[test]
    fn turning_the_phone_changes_how_far_the_pointer_can_go() {
        let bridge = test_bridge(Arc::new(CountingSink::default()));
        let cursor = || *bridge.cursor.lock().unwrap();
        bridge.warp_absolute(5000., 5000.).unwrap();
        assert_eq!(cursor(), (1079., 2399.));
        let mut wide = *bridge.display.lock().unwrap();
        std::mem::swap(&mut wide.pixel_width, &mut wide.pixel_height);
        InputInjector::update_display_bounds(&*bridge, wide);
        assert_eq!(cursor(), (1079., 1079.));
        bridge.move_delta(5000., 5000.).unwrap();
        assert_eq!(cursor(), (2399., 1079.));
    }

    #[test]
    fn closed_bridge_rejects_subsequent_capture_immediately_without_invoking_host() {
        let sink = Arc::new(CountingSink::default());
        let bridge = test_bridge(Arc::clone(&sink));
        bridge.cancel_pending_screenshots();

        let started = std::time::Instant::now();
        let res = bridge.capture_screen(&ScreenCaptureRequest {
            request_id: 1,
            region: None,
            max_width: Some(1080),
            format: ImageFormat::Png,
        });
        assert!(res.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(sink.calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn screenshot_ids_are_globally_unique_across_replacement_bridges() {
        let sink1 = Arc::new(CountingSink::default());
        let b1 = test_bridge(Arc::clone(&sink1));
        let sink2 = Arc::new(CountingSink::default());
        let b2 = test_bridge(Arc::clone(&sink2));

        let b1_ref = Arc::clone(&b1);
        let t1 = std::thread::spawn(move || {
            let _ = b1_ref.capture_screen(&ScreenCaptureRequest {
                request_id: 1,
                region: None,
                max_width: Some(1080),
                format: ImageFormat::Png,
            });
        });
        while sink1.shot_requests.lock().unwrap().is_empty() {
            std::thread::yield_now();
        }
        let id1 = sink1.shot_requests.lock().unwrap()[0];
        b1.cancel_pending_screenshots();
        t1.join().unwrap();

        let b2_ref = Arc::clone(&b2);
        let t2 = std::thread::spawn(move || {
            let _ = b2_ref.capture_screen(&ScreenCaptureRequest {
                request_id: 1,
                region: None,
                max_width: Some(1080),
                format: ImageFormat::Png,
            });
        });
        while sink2.shot_requests.lock().unwrap().is_empty() {
            std::thread::yield_now();
        }
        let id2 = sink2.shot_requests.lock().unwrap()[0];
        assert_ne!(id1, id2, "replacement bridge must never reuse request IDs");
        // Completing id1 on b2 must NOT satisfy id2.
        b2.complete_screenshot(id1, Ok((10, 10, vec![1, 2, 3])));
        b2.cancel_pending_screenshots();
        t2.join().unwrap();
    }

    #[derive(Debug, Default)]
    struct EnhancedSink {
        ui_trees: Mutex<Vec<u64>>,
        ui_actions: Mutex<Vec<(u64, String)>>,
        commands: Mutex<Vec<(u64, String)>>,
    }

    impl MobileHostSink for EnhancedSink {
        fn on_ui_event(&self, _payload: &serde_json::Value) {}
        fn on_log(&self, _level: &str, _message: &str) {}
        fn on_clipboard_write(
            &self,
            _source: Option<&str>,
            _offer_id: Option<u64>,
            _text: &str,
            _sensitive: bool,
            _auto_sync: bool,
        ) {
        }
        fn on_screenshot_request(&self, _request_id: u64, _max_width: u32) {}
        fn supports_enhanced_shell(&self) -> bool {
            true
        }
        fn on_ui_tree_request(&self, request_id: u64, _max_depth: u16, _include_invisible: bool) -> bool {
            self.ui_trees.lock().unwrap().push(request_id);
            true
        }
        fn on_ui_action_request(&self, request_id: u64, action_json: &str) -> bool {
            self.ui_actions
                .lock()
                .unwrap()
                .push((request_id, action_json.to_owned()));
            true
        }
        fn on_command_exec_request(&self, request_id: u64, request_json: &str) -> bool {
            self.commands
                .lock()
                .unwrap()
                .push((request_id, request_json.to_owned()));
            true
        }
    }

    fn android_test_bridge(sink: Arc<EnhancedSink>) -> Arc<MobilePlatformBridge> {
        let (bridge, _bundle) = MobilePlatformBridge::new(
            sink,
            MobileBridgeConfig {
                platform_label: "Android",
                log_lazy_clipboard_offer: false,
                screenshot_timeout_message: "timeout",
            },
            DisplaySpec::from_diagonal_inches(1080, 2400, 6.5, 3.0),
        );
        bridge
    }

    #[test]
    fn android_bridge_ui_tree_and_action_roundtrips() {
        let sink = Arc::new(EnhancedSink::default());
        let bridge = android_test_bridge(Arc::clone(&sink));

        let b_tree = Arc::clone(&bridge);
        let t_tree = std::thread::spawn(move || {
            b_tree.dump_ui_tree(&UiTreeRequest {
                request_id: 42,
                max_depth: Some(10),
                include_invisible: false,
            })
        });
        while sink.ui_trees.lock().unwrap().is_empty() {
            std::thread::yield_now();
        }
        let tree_id = sink.ui_trees.lock().unwrap()[0];
        bridge.complete_ui_tree(
            tree_id,
            Ok(UiTreeResponse {
                request_id: 0,
                ok: true,
                foreground_package: Some("com.android.settings".to_owned()),
                display_width: 1080,
                display_height: 2400,
                nodes: Vec::new(),
                error: None,
            }),
        );
        let tree_resp = t_tree.join().unwrap().unwrap();
        assert_eq!(tree_resp.request_id, 42);
        assert_eq!(
            tree_resp.foreground_package.as_deref(),
            Some("com.android.settings")
        );

        let b_act = Arc::clone(&bridge);
        let t_act = std::thread::spawn(move || {
            b_act.perform_ui_action(&AgentUiAction::OpenApp {
                package: "com.android.settings".to_owned(),
            })
        });
        while sink.ui_actions.lock().unwrap().is_empty() {
            std::thread::yield_now();
        }
        let (act_id, act_json) = sink.ui_actions.lock().unwrap()[0].clone();
        assert!(act_json.contains("open_app"));
        bridge.complete_ui_action(act_id, Ok(()));
        t_act.join().unwrap().unwrap();
    }

    #[test]
    fn android_bridge_enhanced_shell_mode_toggle_and_roundtrip() {
        let sink = Arc::new(EnhancedSink::default());
        let bridge = android_test_bridge(Arc::clone(&sink));

        assert!(matches!(
            bridge.custom_command_support(),
            CustomCommandSupport::Unavailable(_)
        ));
        let denied = bridge.exec_custom_command(&RemoteCommandRequest {
            request_id: 1,
            command: "id".to_owned(),
            args: Vec::new(),
            cwd: None,
            timeout_ms: 5000,
            use_shell: true,
        });
        assert!(denied.is_err());

        bridge.set_enhanced_mode_ready(true);
        assert_eq!(
            bridge.custom_command_support(),
            CustomCommandSupport::Available
        );
        let b_cmd = Arc::clone(&bridge);
        let t_cmd = std::thread::spawn(move || {
            b_cmd.exec_custom_command(&RemoteCommandRequest {
                request_id: 99,
                command: "id".to_owned(),
                args: Vec::new(),
                cwd: None,
                timeout_ms: 5000,
                use_shell: true,
            })
        });
        while sink.commands.lock().unwrap().is_empty() {
            std::thread::yield_now();
        }
        let (cmd_id, _) = sink.commands.lock().unwrap()[0].clone();
        bridge.complete_command_exec(
            cmd_id,
            Ok(RemoteCommandResult {
                request_id: 0,
                target_device: "android-test".to_owned(),
                transport: "native_quic_enhanced".to_owned(),
                execution_account: "shell".to_owned(),
                outcome: unbezel_proto::CommandOutcome::Completed,
                exit_code: Some(0),
                stdout: "uid=2000(shell)\n".to_owned(),
                stderr: String::new(),
                duration_ms: 12,
                denial_reason: None,
                error: None,
            }),
        );
        let cmd_resp = t_cmd.join().unwrap().unwrap();
        assert_eq!(cmd_resp.request_id, 99);
        assert_eq!(cmd_resp.execution_account, "shell");
        assert!(cmd_resp.stdout.contains("uid=2000"));
    }

    #[test]
    fn remote_clipboard_write_suppresses_echo_publish_and_allows_genuine_local_changes() {
        let sink = Arc::new(CountingSink::default());
        let bridge = test_bridge(sink);

        bridge
            .write_remote_clipboard(
                &DeviceId::new("mac-1"),
                PayloadId(1),
                "text/plain",
                b"from-desktop",
                false,
                true,
            )
            .expect("write remote clipboard");
        let after_remote_seq = bridge
            .read_local_meta()
            .expect("meta")
            .expect("some")
            .sequence;

        let now = Instant::now();
        assert_eq!(
            bridge.update_local_clipboard_for_publish("from-desktop".to_owned(), false, now),
            None,
            "immediate automatic echo of remote-written clipboard text must be suppressed"
        );
        assert_eq!(
            bridge
                .read_local_meta()
                .expect("meta")
                .expect("some")
                .sequence,
            after_remote_seq,
            "suppressed echo must not advance bridge sequence"
        );

        // Explicit manual push must bypass the echo suppression window immediately.
        let manual_seq = bridge
            .update_local_clipboard_for_publish("from-desktop".to_owned(), true, now)
            .expect("explicit manual push must bypass echo suppression");
        assert!(manual_seq > after_remote_seq);

        // Re-write remotely so we can verify automatic distinct local copy & re-copy behavior.
        bridge
            .write_remote_clipboard(
                &DeviceId::new("mac-1"),
                PayloadId(99),
                "text/plain",
                b"from-desktop",
                false,
                true,
            )
            .expect("re-write remote clipboard");
        let after_second_remote_seq = bridge
            .read_local_meta()
            .expect("meta")
            .expect("some")
            .sequence;

        // Copying genuinely different text on mobile publishes immediately and clears remote-origin state.
        let local_seq = bridge
            .update_local_clipboard_for_publish("copied-on-phone".to_owned(), false, now)
            .expect("distinct local copy must publish");
        assert!(local_seq > after_second_remote_seq);

        // Re-copying the earlier text after a distinct local copy is allowed.
        let recopy_seq = bridge
            .update_local_clipboard_for_publish("from-desktop".to_owned(), false, now)
            .expect("re-copy after distinct local clipboard change must publish");
        assert!(recopy_seq > local_seq);

        // After a fresh remote write, waiting past the echo window allows automatic publish again.
        bridge
            .write_remote_clipboard(
                &DeviceId::new("mac-1"),
                PayloadId(2),
                "text/plain",
                b"from-desktop-2",
                false,
                true,
            )
            .expect("second remote write");
        assert_eq!(
            bridge.update_local_clipboard_for_publish(
                "from-desktop-2".to_owned(),
                false,
                Instant::now() + REMOTE_CLIPBOARD_ECHO_WINDOW + Duration::from_millis(10),
            ),
            Some(
                bridge
                    .read_local_meta()
                    .expect("meta")
                    .expect("some")
                    .sequence
            ),
            "publish after echo suppression window must succeed"
        );
    }
}
