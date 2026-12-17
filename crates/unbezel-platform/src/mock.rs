//! Deterministic in-memory platform backend for M2/M3 end-to-end tests and perf gates.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

use unbezel_proto::{ButtonState, Edge, KeyCode, KeyState, MouseButton, PayloadOffer};

use crate::{
    error::PlatformError,
    latency::{HookDispatcher, HookLatencySnapshot, HookLatencyTracker},
    traits::{
        ClipboardBackend, EdgeCatcher, InputCapture, InputInjector, LocalClipboardMeta,
        PlatformBundle, PlatformEvent,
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
    ReleaseAll,
}

#[derive(Debug, Default)]
struct MockState {
    injected: Vec<InjectedAction>,
    held_keys: Vec<KeyCode>,
    held_buttons: Vec<MouseButton>,
    last_warp: Option<(f32, f32)>,
    clipboard_seq: u64,
    clipboard_data: HashMap<String, Vec<u8>>,
    remote_lazy_offers: Vec<PayloadOffer>,
    clipboard_reads: usize,
    active_edge: Option<Edge>,
    shelf_count: usize,
}

/// Inspectable handle paired with a [`PlatformBundle`] for deterministic automation.
#[derive(Debug, Clone)]
pub struct MockPlatform {
    locked: Arc<AtomicBool>,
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
            dispatcher,
            state: Arc::new(Mutex::new(MockState::default())),
        };
        let arc: Arc<Self> = Arc::new(handle.clone());
        let bundle = PlatformBundle {
            capture: arc.clone(),
            injector: arc.clone(),
            clipboard: arc.clone(),
            edge_catcher: arc,
            events: rx,
        };
        (handle, bundle)
    }

    pub fn emit_event(&self, event: PlatformEvent) {
        self.dispatcher.dispatch(event);
    }

    pub fn is_capture_locked(&self) -> bool {
        self.locked.load(Ordering::Acquire)
    }

    pub fn injected_actions(&self) -> Vec<InjectedAction> {
        self.state.lock().expect("lock").injected.clone()
    }

    pub fn held_keys(&self) -> Vec<KeyCode> {
        self.state.lock().expect("lock").held_keys.clone()
    }

    pub fn set_local_clipboard(&self, mime_type: &str, bytes: Vec<u8>) {
        let mut guard = self.state.lock().expect("lock");
        guard.clipboard_seq += 1;
        guard.clipboard_data.clear();
        guard.clipboard_data.insert(mime_type.to_owned(), bytes);
    }

    pub fn clipboard_read_count(&self) -> usize {
        self.state.lock().expect("lock").clipboard_reads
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
    fn set_capture_locked(&self, locked: bool) -> Result<(), PlatformError> {
        self.locked.store(locked, Ordering::Release);
        Ok(())
    }

    fn release_and_warp(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        self.locked.store(false, Ordering::Release);
        self.state.lock().expect("lock").last_warp = Some((x_px, y_px));
        Ok(())
    }

    fn hook_latency_snapshot(&self) -> HookLatencySnapshot {
        self.dispatcher.tracker().snapshot()
    }
}

impl InputInjector for MockPlatform {
    fn move_delta(&self, dx: f32, dy: f32) -> Result<(), PlatformError> {
        self.state
            .lock()
            .expect("lock")
            .injected
            .push(InjectedAction::MoveDelta(dx, dy));
        Ok(())
    }

    fn warp_absolute(&self, x_px: f32, y_px: f32) -> Result<(), PlatformError> {
        self.state
            .lock()
            .expect("lock")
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

    fn release_all(&self) -> Result<(), PlatformError> {
        let mut guard = self.state.lock().expect("lock");
        let keys: Vec<KeyCode> = guard.held_keys.drain(..).collect();
        for k in keys {
            guard.injected.push(InjectedAction::Key(k, KeyState::Up));
        }
        let buttons: Vec<MouseButton> = guard.held_buttons.drain(..).collect();
        for b in buttons {
            guard
                .injected
                .push(InjectedAction::MouseButton(b, ButtonState::Up));
        }
        guard.injected.push(InjectedAction::ReleaseAll);
        Ok(())
    }
}

impl ClipboardBackend for MockPlatform {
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
        guard.clipboard_seq += 1;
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
