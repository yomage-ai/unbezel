//! Deterministic in-memory platform backend for M2/M3 end-to-end tests and perf gates.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

use unbezel_proto::{
    ButtonState, CapturedScreen, Edge, KeyCode, KeyState, MouseButton, PayloadOffer,
    ScreenCaptureRequest,
};

use crate::{
    capture::{generate_synthetic_png, process_png_bytes},
    error::PlatformError,
    latency::{HookDispatcher, HookLatencySnapshot, HookLatencyTracker},
    traits::{
        ClipboardBackend, EdgeCatcher, InputCapture, InputInjector, LocalClipboardMeta,
        PlatformBundle, PlatformEvent, ScreenCapture,
    },
};

/// Recorded synthetic injection action observed by [`MockPlatform`].
#[derive(Debug, Clone, PartialEq)]
pub enum InjectedAction {
    MoveDelta(f32, f32),
    WarpAbsolute(f32, f32),
    Scroll(f32, f32),
    Key(KeyCode, KeyState),
    MouseButton(MouseButton, ButtonState),
    TypeText(String),
    ReleaseAll,
    SendSas,
}

struct MockProvider(crate::PrepareDroppedFile);
impl std::fmt::Debug for MockProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MockProvider")
    }
}

#[derive(Debug, Default)]
struct MockState {
    injected: Vec<InjectedAction>,
    held_keys: Vec<KeyCode>,
    held_buttons: Vec<MouseButton>,
    cursor: (f32, f32),
    last_warp: Option<(f32, f32)>,
    drag_paths: Vec<std::path::PathBuf>,
    peer_drag: Option<(MockProvider, crate::DragControl, bool)>,
    drag_token: u64,
    drag_pasteboard_disabled: bool,
    drag_token_unavailable: bool,
    drag_has_files: bool,
    external_drag_candidate: bool,
    clipboard_seq: u64,
    file_paths: Vec<std::path::PathBuf>,
    file_polls: usize,
    file_provider: Option<MockProvider>,
    clipboard_data: HashMap<String, Vec<u8>>,
    remote_lazy_offers: Vec<PayloadOffer>,
    clipboard_reads: usize,
    clipboard_writes: usize,
    active_edge: Option<Edge>,
    shelf_count: usize,
}

/// Inspectable handle paired with a [`PlatformBundle`] for deterministic automation.
#[derive(Debug, Clone)]
pub struct MockPlatform {
    locked: Arc<AtomicBool>,
    kb_passthrough: Arc<AtomicBool>,
    dispatcher: HookDispatcher,
    state: Arc<Mutex<MockState>>,
}

impl MockPlatform {
    pub fn create() -> (Self, PlatformBundle) {
        let (tx, rx) = mpsc::sync_channel(4096);
        let tracker = Arc::new(HookLatencyTracker::new());
        let dispatcher = HookDispatcher::new(tx, tracker);
        let handle = Self {
            locked: Arc::new(AtomicBool::new(false)),
            kb_passthrough: Arc::new(AtomicBool::new(false)),
            dispatcher,
            state: Arc::new(Mutex::new(MockState::default())),
        };
        let arc: Arc<Self> = Arc::new(handle.clone());
        let bundle = PlatformBundle {
            capture: arc.clone(),
            injector: arc.clone(),
            clipboard: arc.clone(),
            edge_catcher: arc.clone(),
            screen_capture: arc,
            events: rx,
        };
        (handle, bundle)
    }

    pub fn begin_file_drag(&self, paths: Vec<std::path::PathBuf>) {
        self.state.lock().expect("lock").drag_paths = paths;
        self.begin_drag(true);
    }

    pub fn peer_drag(&self) -> Option<(crate::PrepareDroppedFile, crate::DragControl, bool)> {
        let state = self.state.lock().expect("lock");
        let (prepare, control, local) = state.peer_drag.as_ref()?;
        Some((prepare.0.clone(), control.clone(), *local))
    }

    /// Simulate Finder starting a drag without changing the system pasteboard.
    pub fn begin_drag(&self, has_files: bool) {
        let mut state = self.state.lock().expect("lock");
        state.drag_token += 1;
        state.drag_has_files = has_files;
    }

    /// Simulate a platform without a readable drag pasteboard (Windows).
    pub fn set_drag_pasteboard_supported(&self, supported: bool) {
        self.state.lock().expect("lock").drag_pasteboard_disabled = !supported;
    }

    /// Simulate a temporarily unavailable macOS drag-pasteboard snapshot (e.g. delayed async
    /// main-thread refresh) while `supports_drag_pasteboard()` remains `true`.
    pub fn set_drag_token_unavailable(&self, unavailable: bool) {
        self.state.lock().expect("lock").drag_token_unavailable = unavailable;
    }

    /// Simulate whether an external OS OLE/Shell drag-and-drop session is active (Windows).
    pub fn set_external_drag_candidate(&self, active: bool) {
        self.state.lock().expect("lock").external_drag_candidate = active;
    }

    pub fn emit_event(&self, event: PlatformEvent) {
        self.dispatcher.dispatch(event);
    }

    pub fn is_capture_locked(&self) -> bool {
        self.locked.load(Ordering::Acquire)
    }

    pub fn is_keyboard_passthrough(&self) -> bool {
        self.kb_passthrough.load(Ordering::Acquire)
    }

    pub fn injected_actions(&self) -> Vec<InjectedAction> {
        self.state.lock().expect("lock").injected.clone()
    }

    pub fn held_keys(&self) -> Vec<KeyCode> {
        self.state.lock().expect("lock").held_keys.clone()
    }

    pub fn copy_files(&self, paths: Vec<std::path::PathBuf>) {
        let mut state = self.state.lock().expect("lock");
        state.clipboard_seq += 1;
        state.clipboard_data.clear();
        state.file_provider = None;
        state.file_paths = paths;
    }

    pub fn file_poll_count(&self) -> usize {
        self.state.lock().expect("lock").file_polls
    }

    pub fn file_provider(&self) -> Option<crate::PrepareDroppedFile> {
        self.state
            .lock()
            .expect("lock")
            .file_provider
            .as_ref()
            .map(|p| p.0.clone())
    }

    pub fn set_local_clipboard(&self, mime_type: &str, bytes: Vec<u8>) {
        let mut guard = self.state.lock().expect("lock");
        guard.file_paths.clear();
        guard.file_provider = None;
        guard.clipboard_seq += 1;
        guard.clipboard_data.clear();
        guard.clipboard_data.insert(mime_type.to_owned(), bytes);
    }

    pub fn clipboard_read_count(&self) -> usize {
        self.state.lock().expect("lock").clipboard_reads
    }

    pub fn clipboard_write_count(&self) -> usize {
        self.state.lock().expect("lock").clipboard_writes
    }

    pub fn get_clipboard_bytes(&self, mime_type: &str) -> Option<Vec<u8>> {
        self.state
            .lock()
            .expect("lock")
            .clipboard_data
            .get(mime_type)
            .cloned()
    }

    pub fn remote_lazy_offers(&self) -> Vec<PayloadOffer> {
        self.state.lock().expect("lock").remote_lazy_offers.clone()
    }

    pub fn shelf_badge_count(&self) -> usize {
        self.state.lock().expect("lock").shelf_count
    }
}

impl InputCapture for MockPlatform {
    fn supports_drag_pasteboard(&self) -> bool {
        !self.state.lock().expect("lock").drag_pasteboard_disabled
    }

    fn drag_pasteboard_token(&self) -> Option<u64> {
        let state = self.state.lock().expect("lock");
        (!state.drag_pasteboard_disabled && !state.drag_token_unavailable)
            .then_some(state.drag_token)
    }

    fn invalidate_drag_pasteboard_baseline(&self) {}

    fn refresh_drag_pasteboard_token(&self) -> Option<u64> {
        let state = self.state.lock().expect("lock");
        (!state.drag_pasteboard_disabled && !state.drag_token_unavailable)
            .then_some(state.drag_token)
    }

    fn drag_has_files(&self) -> bool {
        self.state.lock().expect("lock").drag_has_files
    }

    fn drag_paths(&self) -> Vec<std::path::PathBuf> {
        self.state.lock().expect("lock").drag_paths.clone()
    }

    fn start_peer_drag(
        &self,
        _: Vec<(std::path::PathBuf, bool)>,
        prepare: crate::PrepareDroppedFile,
        control: crate::DragControl,
        local_mouse: bool,
    ) -> Result<(), PlatformError> {
        self.state.lock().expect("lock").peer_drag =
            Some((MockProvider(prepare), control, local_mouse));
        Ok(())
    }

    fn prepare_drag_probe(&self) {}

    fn external_drag_candidate(&self) -> bool {
        self.state.lock().expect("lock").external_drag_candidate
    }

    fn set_capture_locked(&self, locked: bool) -> Result<(), PlatformError> {
        self.locked.store(locked, Ordering::Release);
        if locked {
            self.kb_passthrough.store(false, Ordering::Release);
        }
        Ok(())
    }

    fn set_keyboard_passthrough(&self, enabled: bool) -> Result<(), PlatformError> {
        self.kb_passthrough.store(enabled, Ordering::Release);
        Ok(())
    }

    fn release_and_warp(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        self.locked.store(false, Ordering::Release);
        self.kb_passthrough.store(false, Ordering::Release);
        self.state.lock().expect("lock").last_warp = Some((x_px, y_px));
        Ok(())
    }

    fn hook_latency_snapshot(&self) -> HookLatencySnapshot {
        self.dispatcher.tracker().snapshot()
    }
}

impl InputInjector for MockPlatform {
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        let mut guard = self.state.lock().expect("lock");
        guard.cursor.0 += dx;
        guard.cursor.1 += dy;
        guard.injected.push(InjectedAction::MoveDelta(dx, dy));
        Ok(())
    }

    fn warp_absolute(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        let mut guard = self.state.lock().expect("lock");
        guard.cursor = (x_px, y_px);
        guard
            .injected
            .push(InjectedAction::WarpAbsolute(x_px, y_px));
        Ok(())
    }

    fn scroll(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        self.state
            .lock()
            .expect("lock")
            .injected
            .push(InjectedAction::Scroll(dx, dy));
        Ok(())
    }

    fn key(&self, code: KeyCode, state: KeyState) -> Result<(), PlatformError> {
        let mut guard = self.state.lock().expect("lock");
        match state {
            KeyState::Down => {
                if !guard.held_keys.contains(&code) {
                    guard.held_keys.push(code);
                }
            }
            KeyState::Up => guard.held_keys.retain(|k| *k != code),
        }
        guard.injected.push(InjectedAction::Key(code, state));
        Ok(())
    }

    fn mouse_button(&self, button: MouseButton, state: ButtonState) -> Result<(), PlatformError> {
        let mut guard = self.state.lock().expect("lock");
        match state {
            ButtonState::Down => {
                if !guard.held_buttons.contains(&button) {
                    guard.held_buttons.push(button);
                }
            }
            ButtonState::Up => guard.held_buttons.retain(|b| *b != button),
        }
        guard
            .injected
            .push(InjectedAction::MouseButton(button, state));
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), PlatformError> {
        self.state
            .lock()
            .expect("lock")
            .injected
            .push(InjectedAction::TypeText(text.to_owned()));
        Ok(())
    }

    fn release_all(&self) -> Result<(), PlatformError> {
        let mut guard = self.state.lock().expect("lock");
        let keys = std::mem::take(&mut guard.held_keys);
        for k in keys {
            guard.injected.push(InjectedAction::Key(k, KeyState::Up));
        }
        let buttons = std::mem::take(&mut guard.held_buttons);
        for b in buttons {
            guard
                .injected
                .push(InjectedAction::MouseButton(b, ButtonState::Up));
        }
        guard.injected.push(InjectedAction::ReleaseAll);
        Ok(())
    }

    fn cursor_position(&self) -> (f32, f32) {
        self.state.lock().expect("lock").cursor
    }

    fn held_keys(&self) -> Vec<KeyCode> {
        self.state.lock().expect("lock").held_keys.clone()
    }

    fn held_buttons(&self) -> Vec<MouseButton> {
        self.state.lock().expect("lock").held_buttons.clone()
    }

    fn send_sas(&self) -> Result<(), PlatformError> {
        self.state
            .lock()
            .expect("lock")
            .injected
            .push(InjectedAction::SendSas);
        Ok(())
    }
}

impl ScreenCapture for MockPlatform {
    fn capture_screen(
        &self,
        req: &ScreenCaptureRequest,
    ) -> Result<CapturedScreen, PlatformError> {
        let (src_w, src_h) = req
            .region
            .map_or((320, 180), |r| (r.width.max(1), r.height.max(1)));
        let raw = generate_synthetic_png(src_w, src_h)?;
        let (width, height, bytes) = process_png_bytes(&raw, req.max_width)?;
        Ok(CapturedScreen {
            request_id: req.request_id,
            width,
            height,
            logical_width: src_w,
            logical_height: src_h,
            scale_factor: 1.0,
            mime_type: "image/png".to_owned(),
            bytes,
        })
    }
}

impl ClipboardBackend for MockPlatform {
    fn file_clipboard_sequence(&self) -> Option<u64> {
        let mut state = self.state.lock().expect("lock");
        state.file_polls += 1;
        Some(state.clipboard_seq)
    }
    fn local_clipboard_sequence(&self) -> Option<u64> {
        let state = self.state.lock().expect("lock");
        (!state.clipboard_data.is_empty() || !state.file_paths.is_empty())
            .then_some(state.clipboard_seq)
    }
    fn read_local_files(&self) -> Result<Vec<std::path::PathBuf>, PlatformError> {
        Ok(self.state.lock().expect("lock").file_paths.clone())
    }
    fn install_file_clipboard(
        &self,
        _: &[(std::path::PathBuf, bool)],
        prepare: crate::PrepareDroppedFile,
    ) -> Result<(), PlatformError> {
        let mut state = self.state.lock().expect("lock");
        state.clipboard_seq += 1;
        state.file_paths.clear();
        state.clipboard_data.clear();
        state.file_provider = Some(MockProvider(prepare));
        Ok(())
    }

    fn read_local_meta(&self) -> Result<Option<LocalClipboardMeta>, PlatformError> {
        let guard = self.state.lock().expect("lock");
        if guard.clipboard_data.is_empty() {
            return Ok(None);
        }
        let mime_types: Vec<String> = guard.clipboard_data.keys().cloned().collect();
        let total_bytes: u64 = guard.clipboard_data.values().map(|v| v.len() as u64).sum();
        Ok(Some(LocalClipboardMeta {
            sequence: guard.clipboard_seq,
            mime_types,
            total_bytes,
        }))
    }

    fn read_local_bytes(&self, mime_type: &str) -> Result<Vec<u8>, PlatformError> {
        let mut guard = self.state.lock().expect("lock");
        guard.clipboard_reads += 1;
        guard
            .clipboard_data
            .get(mime_type)
            .cloned()
            .ok_or_else(|| PlatformError::Clipboard(format!("mime `{mime_type}` not present")))
    }

    fn advertise_remote_lazy(&self, offer: &PayloadOffer) -> Result<(), PlatformError> {
        self.state
            .lock()
            .expect("lock")
            .remote_lazy_offers
            .push(offer.clone());
        Ok(())
    }

    fn write_local_bytes(&self, mime_type: &str, bytes: &[u8]) -> Result<(), PlatformError> {
        let mut guard = self.state.lock().expect("lock");
        guard.file_paths.clear();
        guard.file_provider = None;
        guard.clipboard_seq += 1;
        guard.clipboard_writes += 1;
        guard
            .clipboard_data
            .insert(mime_type.to_owned(), bytes.to_vec());
        Ok(())
    }
}

impl EdgeCatcher for MockPlatform {
    fn set_active_edge(
        &self,
        edge: Option<Edge>,
        shelf_item_count: usize,
    ) -> Result<(), PlatformError> {
        let mut guard = self.state.lock().expect("lock");
        guard.active_edge = edge;
        guard.shelf_count = shelf_item_count;
        Ok(())
    }
}
