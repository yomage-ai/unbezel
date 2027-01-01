//! Shared mobile runtime engine combining [`MobileSpace`], [`MobilePlatformBridge`],
//! and [`MobileUiStore`] for both Android and iOS FFI crates.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle, ThreadId},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::runtime::{Handle, Runtime};
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_proto::{
    DeviceInfo, DeviceNotification, DeviceNotificationDismiss, DisplaySpec, RemoteCommandResult,
    UiTreeResponse,
};
use unbezel_runtime::{
    mobile_space::{
        LatestUspCursor, LatestUspFrame, MobileNativeSurface, MobileSpace, OtpDeliveryReport,
        ViewportTransform, mouse_button_from_code, parse_key_code,
    },
    personal::PersonalSpace,
    split_platform_bundle,
};
use unbezel_transport::NodeIdentity;

use crate::{
    bridge::{MobileBridgeConfig, MobileHostSink, MobilePlatformBridge},
    projection::{
        MobileAction, MobileSidebandEvent, MobileUiConfig, MobileUiSnapshot, MobileUiStore,
        ShelfWatchdogPoll,
    },
};

const SHELF_TIMEOUT_SECS: u64 = 60;

static NEXT_ENGINE_ID: AtomicU64 = AtomicU64::new(1);

/// Initialization parameters passed by Android or iOS FFI entrypoints.
#[derive(Debug)]
pub struct MobileEngineConfig {
    pub local_device: DeviceInfo,
    pub inbox_dir: PathBuf,
    pub bridge: MobileBridgeConfig,
    pub ui: MobileUiConfig,
    pub startup_log: String,
}

/// Fine-grained mobile remote access settings synchronized from Android/iOS host UI.
#[derive(Debug, Clone, Default)]
pub struct MobileRemotePermissions {
    pub allow_agent: bool,
    pub file_read: bool,
    pub file_write: bool,
    pub command_exec: bool,
    pub enhanced_ready: bool,
    pub allowed_file_roots: Vec<String>,
}

/// Summary returned to Android/iOS immediately after starting [`MobileEngine`].
#[derive(Debug)]
pub struct MobileInitSummary {
    pub engine_id: u64,
    pub fingerprint: String,
    pub personal: Value,
    pub snapshot: Value,
}

enum HostDelivery {
    UiEvent(Value),
    Log { level: String, message: String },
}

/// Ordered asynchronous event dispatcher ensuring UI snapshots and sidebands arrive in exact
/// `snapshot_version` order without ever holding internal engine/UI locks during host callbacks.
struct OrderedEventQueue {
    engine_id: u64,
    tx: OrderedMutex<Option<mpsc::Sender<HostDelivery>>>,
    worker: OrderedMutex<Option<(ThreadId, JoinHandle<()>)>>,
}

impl OrderedEventQueue {
    fn start(engine_id: u64, sink: Arc<dyn MobileHostSink>) -> Arc<Self> {
        let (tx, rx) = mpsc::channel::<HostDelivery>();
        let handle = thread::Builder::new()
            .name(format!("unbezel-mobile-events-{engine_id}"))
            .spawn(move || {
                while let Ok(msg) = rx.recv() {
                    match msg {
                        HostDelivery::UiEvent(val) => sink.on_ui_event(&val),
                        HostDelivery::Log { level, message } => sink.on_log(&level, &message),
                    }
                }
            })
            .expect("spawn mobile event delivery thread");
        let tid = handle.thread().id();
        Arc::new(Self {
            engine_id,
            tx: OrderedMutex::new(Some(tx), LockRank::MOBILE_BRIDGE, "OrderedEventQueue::tx"),
            worker: OrderedMutex::new(
                Some((tid, handle)),
                LockRank::MOBILE_BRIDGE,
                "OrderedEventQueue::worker",
            ),
        })
    }

    fn enqueue_snapshot(&self, snapshot: &MobileUiSnapshot) {
        if let Ok(val) = serde_json::to_value(snapshot) {
            self.enqueue_ui_event(json!({
                "type": "ui_snapshot",
                "engine_id": self.engine_id,
                "snapshot": val,
            }));
        }
    }

    fn enqueue_sideband(&self, event: &MobileSidebandEvent) {
        match event {
            MobileSidebandEvent::Log { level, message } => self.enqueue_log(level, message),
            other => {
                if let Ok(mut val) = serde_json::to_value(other) {
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("engine_id".to_owned(), json!(self.engine_id));
                    }
                    self.enqueue_ui_event(val);
                }
            }
        }
    }

    fn enqueue_ui_event(&self, payload: Value) {
        if let Ok(guard) = self.tx.lock()
            && let Some(tx) = guard.as_ref()
        {
            let _ = tx.send(HostDelivery::UiEvent(payload));
        }
    }

    fn enqueue_log(&self, level: &str, message: &str) {
        if let Ok(guard) = self.tx.lock()
            && let Some(tx) = guard.as_ref()
        {
            let _ = tx.send(HostDelivery::Log {
                level: level.to_owned(),
                message: message.to_owned(),
            });
        }
    }

    fn close_and_join(&self) {
        if let Ok(mut guard) = self.tx.lock() {
            guard.take();
        }
        let worker = self.worker.lock().ok().and_then(|mut g| g.take());
        if let Some((tid, handle)) = worker
            && thread::current().id() != tid
        {
            let _ = handle.join();
        }
    }
}

/// Authoritative mobile engine shared by `unbezel-android` and `unbezel-ios`.
pub struct MobileEngine {
    engine_id: u64,
    personal: MobileSpace,
    bridge: Arc<MobilePlatformBridge>,
    ui: Arc<OrderedMutex<MobileUiStore>>,
    events: Arc<OrderedEventQueue>,
    rt: Runtime,
}

impl std::fmt::Debug for MobileEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MobileEngine")
            .field("engine_id", &self.engine_id)
            .field("bridge", &self.bridge)
            .finish_non_exhaustive()
    }
}

impl Drop for MobileEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl MobileEngine {
    #[allow(clippy::too_many_lines)]
    pub fn start(
        config: MobileEngineConfig,
        sink: Arc<dyn MobileHostSink>,
    ) -> Result<(Self, MobileInitSummary), String> {
        let engine_id = NEXT_ENGINE_ID.fetch_add(1, Ordering::Relaxed);
        let id_path = config
            .inbox_dir
            .parent()
            .unwrap_or(&config.inbox_dir)
            .join("unbezel-identity.json");
        let (identity, space) = MobileSpace::load(&id_path, config.local_device.id.as_str())?;
        let fingerprint = identity.fingerprint().to_string();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| format!("build tokio runtime: {e}"))?;

        let events = OrderedEventQueue::start(engine_id, Arc::clone(&sink));
        let frame_sink = Arc::clone(&sink);
        let (bridge, bundle) =
            MobilePlatformBridge::new(sink, config.bridge, config.local_device.display);
        let (services, _) = split_platform_bundle(bundle)?;

        let mut store = MobileUiStore::with_engine_id(config.ui, fingerprint.clone(), engine_id);
        store.open_ledger(
            id_path.with_file_name("table-ui-v1.json"),
            config.inbox_dir.clone(),
        );
        let ui = Arc::new(OrderedMutex::new(
            store,
            LockRank::MOBILE_UI,
            "MobileEngine::ui",
        ));

        // Hook remote clipboard writes using a Weak bridge reference so dropping MobileEngine
        // never leaks a strong Arc cycle.
        {
            let ui_ref = Arc::clone(&ui);
            let events_ref = Arc::clone(&events);
            let weak_bridge = Arc::downgrade(&bridge);
            bridge.set_clipboard_write_hook(Arc::new(move |text, sensitive, auto_sync| {
                if weak_bridge.upgrade().is_none() {
                    return;
                }
                let mut store = ui_ref.lock().expect("ui lock");
                let notice = store.apply_clipboard_write(text, sensitive, auto_sync);
                let snapshot = store.next_snapshot();
                events_ref.enqueue_sideband(&notice);
                events_ref.enqueue_snapshot(&snapshot);
            }));
        }

        events.enqueue_log("ok", &config.startup_log.replace("{fp}", &fingerprint));

        let personal = {
            let _enter = rt.enter();
            let ui_ref = Arc::clone(&ui);
            let events_ref = Arc::clone(&events);
            MobileSpace::start_with_frame_callback(
                config.local_device,
                identity,
                space,
                services,
                config.inbox_dir,
                move |event| {
                    let mut store = ui_ref.lock().expect("ui lock");
                    let (changed, sidebands) = store.apply_runtime_event(&event);
                    if changed {
                        let snap = store.next_snapshot();
                        events_ref.enqueue_snapshot(&snap);
                    }
                    for sideband in &sidebands {
                        events_ref.enqueue_sideband(sideband);
                    }
                },
                Some(Arc::new(move |frame: &LatestUspFrame| {
                    frame_sink.on_usp_frame_ready(
                        frame.session_id,
                        frame.frame_id,
                        frame.width,
                        frame.height,
                        frame.logical_width,
                        frame.logical_height,
                    );
                })),
            )?
        };

        let personal_info = personal.info();
        let initial_snapshot = {
            let store = ui.lock().expect("ui lock");
            let snap = store.snapshot();
            // Only enqueue the baseline snapshot if MobileSpace has not already pushed a newer one.
            if store.snapshot_version() == 1 {
                events.enqueue_snapshot(&snap);
            }
            serde_json::to_value(snap).map_err(|e| format!("serialize snapshot: {e}"))?
        };

        let summary = MobileInitSummary {
            engine_id,
            fingerprint,
            personal: personal_info,
            snapshot: initial_snapshot,
        };
        Ok((
            Self {
                engine_id,
                personal,
                bridge,
                ui,
                events,
                rt,
            },
            summary,
        ))
    }

    pub fn engine_id(&self) -> u64 {
        self.engine_id
    }

    /// Cancels in-flight screenshot requests, synchronously detaches any attached GPU video
    /// surface (`NoGpuSubmitAfterDetach`), breaks hook references, and drains the ordered event
    /// queue. Safe to call multiple times.
    pub fn shutdown(&self) {
        let _ = self.personal.release_all_remote_input();
        self.personal.detach_video_surface_sync();
        self.personal.clear_latest_usp_frame();
        self.bridge.clear_clipboard_write_hook();
        self.bridge.cancel_pending_screenshots();
        self.events.close_and_join();
    }

    /// Attaches a native mobile GPU surface (`CAMetalLayer` / `ANativeWindow` / `AndroidExternalOesWindow`)
    /// for zero-copy USP presentation.
    pub fn attach_video_surface(
        &self,
        surface: MobileNativeSurface,
        width: u32,
        height: u32,
        scale: f32,
    ) -> Result<(), String> {
        self.personal
            .attach_video_surface(surface, width, height, scale)
    }

    /// Resizes the attached mobile GPU surface drawable cleanly on rotation or split-view.
    pub fn resize_video_surface(&self, width: u32, height: u32, scale: f32) -> Result<(), String> {
        self.personal.resize_video_surface(width, height, scale)
    }

    /// Synchronously drains in-flight GPU work and detaches the native surface BEFORE returning.
    pub fn detach_video_surface_sync(&self) {
        self.personal.detach_video_surface_sync();
    }

    /// Returns whether a native mobile GPU surface is currently attached.
    pub fn is_video_surface_attached(&self) -> bool {
        self.personal.is_video_surface_attached()
    }

    /// Updates GPU pinch-to-zoom, pan, and inline 2.2x magnifier uniforms.
    pub fn set_viewport_transform(&self, transform: ViewportTransform) {
        self.personal.set_viewport_transform(transform);
    }

    /// Feeds a host hardware `VBlank` timestamp and period (microseconds) to the `VsyncPll`.
    pub fn report_vblank(&self, timestamp_us: u64, period_us: u64) {
        self.personal.report_vblank(timestamp_us, period_us);
    }

    /// Returns the OpenGL ES `GL_TEXTURE_EXTERNAL_OES` texture name bound for Android `SurfaceTexture`.
    pub fn android_external_oes_texture_id(&self) -> u32 {
        self.personal.android_external_oes_texture_id()
    }

    /// Updates the 4x4 column-major Android `SurfaceTexture.getTransformMatrix` matrix.
    pub fn set_android_oes_transform_matrix(&self, matrix: [f32; 16]) {
        self.personal.set_android_oes_transform_matrix(matrix);
    }

    /// Engages or releases relative pointer lock addressed by numeric `route_token`.
    pub fn set_remote_relative_pointer_lock_by_token(
        &self,
        route_token: u64,
        locked: bool,
    ) -> Result<(), String> {
        self.personal
            .set_remote_relative_pointer_lock_by_token(route_token, locked)
    }

    /// Zero-allocation token-addressed UU-style relative pointer delta (`DatagramFrame::PointerDelta`).
    pub fn send_remote_pointer_delta_by_token(
        &self,
        route_token: u64,
        dx: f32,
        dy: f32,
    ) -> Result<(), String> {
        self.personal
            .send_remote_pointer_delta_by_token(route_token, dx, dy)
    }

    /// Zero-allocation token-addressed UU-style relative mouse button press/release.
    pub fn send_remote_relative_mouse_button_by_token(
        &self,
        route_token: u64,
        button: u8,
        down: bool,
    ) -> Result<(), String> {
        self.personal.send_remote_relative_mouse_button_by_token(
            route_token,
            mouse_button_from_code(button),
            down,
        )
    }

    /// Zero-allocation token-addressed UU-style relative scroll.
    pub fn send_remote_relative_scroll_by_token(
        &self,
        route_token: u64,
        dx: f32,
        dy: f32,
    ) -> Result<(), String> {
        self.personal
            .send_remote_relative_scroll_by_token(route_token, dx, dy)
    }

    /// Sends lease-governed Unicode/IME text (`ControlMessage::InputText`) to the active remote target.
    pub fn send_remote_input_text_active(&self, text: String) -> Result<(), String> {
        self.personal.send_remote_input_text_active(text)
    }

    /// Returns the latest decoded RGBA8 USP live frame without JSON serialization.
    pub fn latest_usp_frame(&self) -> Option<LatestUspFrame> {
        self.personal.latest_usp_frame()
    }

    /// Returns the latest decoupled hardware cursor position/visibility from USP.
    pub fn latest_usp_cursor(&self) -> LatestUspCursor {
        self.personal.latest_usp_cursor()
    }

    /// Clears the cached binary USP latest-frame slot.
    pub fn clear_latest_usp_frame(&self) {
        self.personal.clear_latest_usp_frame();
    }

    /// Engages or releases remote window control (with optional hardware keyboard capture).
    pub fn set_remote_control(&self, route: Option<&str>, keyboard_capture: bool) -> Result<(), String> {
        self.personal.set_remote_control(route, keyboard_capture)
    }

    /// Hot-path normalized pointer move (`0.0..=1.0`) bypassing JSON serialization.
    pub fn send_remote_pointer_move(&self, route: &str, nx: f32, ny: f32) -> Result<(), String> {
        self.personal.send_remote_pointer_move(route, nx, ny)
    }

    /// Hot-path normalized mouse button down/up bypassing JSON serialization.
    pub fn send_remote_mouse_button(
        &self,
        route: &str,
        nx: f32,
        ny: f32,
        button: u8,
        down: bool,
    ) -> Result<(), String> {
        self.personal.send_remote_mouse_button(
            route,
            nx,
            ny,
            mouse_button_from_code(button),
            down,
        )
    }

    /// Hot-path normalized two-axis scroll bypassing JSON serialization.
    pub fn send_remote_scroll(
        &self,
        route: &str,
        nx: f32,
        ny: f32,
        dx: f32,
        dy: f32,
    ) -> Result<(), String> {
        self.personal.send_remote_scroll(route, nx, ny, dx, dy)
    }

    /// Hot-path hardware keyboard key down/up bypassing JSON serialization.
    pub fn send_remote_key(&self, route: &str, code: &str, down: bool) -> Result<(), String> {
        let parsed = parse_key_code(code).ok_or_else(|| format!("未知按键: {code}"))?;
        self.personal.send_remote_key(route, parsed, down)
    }

    /// Hot-path system shortcut chord bypassing JSON serialization.
    pub fn send_remote_hotkey(
        &self,
        route: &str,
        modifiers: &[&str],
        key: &str,
    ) -> Result<(), String> {
        let parsed_mods = modifiers
            .iter()
            .filter_map(|m| parse_key_code(m))
            .collect();
        let parsed_key = parse_key_code(key).ok_or_else(|| format!("未知快捷键主按键: {key}"))?;
        self.personal
            .send_remote_hotkey(route, parsed_mods, parsed_key)
    }

    /// Releases every held key and mouse button and clears remote control focus.
    pub fn release_all_remote_input(&self) -> Result<(), String> {
        self.personal.release_all_remote_input()
    }

    pub fn snapshot_value(&self) -> Result<Value, String> {
        let store = self.ui.lock().map_err(|_| "ui lock".to_owned())?;
        serde_json::to_value(store.snapshot()).map_err(|e| format!("serialize snapshot: {e}"))
    }

    /// Dispatches a typed [`MobileAction`] JSON payload, updates UI projection, and forwards to [`MobileSpace`].
    pub fn dispatch_action(&self, raw_json: &str) -> Result<Value, String> {
        let action: MobileAction =
            serde_json::from_str(raw_json).map_err(|e| format!("invalid mobile action: {e}"))?;

        let (forward_request, err_opt, watchdog) = {
            let mut store = self.ui.lock().map_err(|_| "ui lock".to_owned())?;
            let outcome = store.prepare_action(action.clone());
            if outcome.snapshot_changed {
                let snap = store.next_snapshot();
                self.events.enqueue_snapshot(&snap);
            }
            for sideband in &outcome.sidebands {
                self.events.enqueue_sideband(sideband);
            }
            (
                outcome.forward_request,
                outcome.error,
                outcome.shelf_watchdog,
            )
        };

        if let Some(err) = err_opt {
            return Err(err);
        }

        if let Some(forward) = forward_request
            && let Err(err) = self.personal.request(&forward.to_string())
        {
            let mut store = self.ui.lock().map_err(|_| "ui lock".to_owned())?;
            let notice = store.record_forward_error(&action, &err);
            let snap = store.next_snapshot();
            self.events.enqueue_snapshot(&snap);
            self.events.enqueue_sideband(&notice);
            return Err(err);
        }

        if let Some((pid, attempt, progress_seq)) = watchdog {
            spawn_shelf_watchdog(
                self.rt.handle(),
                Arc::clone(&self.ui),
                Arc::clone(&self.events),
                pid,
                attempt,
                progress_seq,
                Duration::from_secs(SHELF_TIMEOUT_SECS),
            );
        }

        Ok(json!({ "ok": true }))
    }

    /// Low-level escape hatch forwarding raw `MobileSpace` JSON requests (used by legacy/test callers).
    pub fn personal_request(&self, raw: &str) -> Result<Value, String> {
        self.personal.request(raw)
    }

    pub fn push_clipboard(&self, text: String, manual: bool) -> bool {
        let Some(seq) = self
            .bridge
            .update_local_clipboard_for_publish(text, manual, Instant::now())
        else {
            return false;
        };
        self.personal
            .request(&json!({ "action": "publish", "sequence": seq }).to_string())
            .is_ok()
    }

    pub fn set_allow_agent(&self, allow: bool, enabled_log: &str, disabled_log: &str) {
        let _ = self
            .personal
            .request(&json!({ "action": "permission", "allow": allow }).to_string());
        self.events.enqueue_log(
            if allow { "warn" } else { "info" },
            if allow { enabled_log } else { disabled_log },
        );
    }

    /// Updates fine-grained mobile remote permissions and built-in Enhanced Mode readiness.
    pub fn set_remote_permissions(&self, perms: &MobileRemotePermissions, log_msg: Option<&str>) {
        self.bridge.set_enhanced_mode_ready(perms.enhanced_ready);
        let _ = self.personal.request(
            &json!({
                "action": "permission",
                "allow": perms.allow_agent,
                "file_read": perms.file_read,
                "file_write": perms.file_write,
                "command_exec": perms.command_exec,
                "allowed_file_roots": perms.allowed_file_roots,
            })
            .to_string(),
        );
        if let Some(msg) = log_msg {
            self.events.enqueue_log(
                if perms.allow_agent || perms.command_exec || perms.file_write {
                    "warn"
                } else {
                    "info"
                },
                msg,
            );
        }
    }

    pub fn set_enhanced_mode_ready(&self, ready: bool) {
        self.bridge.set_enhanced_mode_ready(ready);
    }

    /// Mirrors a privacy-safe host-side operational log (e.g. Android pairing/accessibility status)
    /// into the runtime's bounded [`UnbezelLogStore`] so remote `unbezel_logs` / `ctl logs` can
    /// diagnose mobile-side issues directly.
    pub fn record_host_log(&self, level: &str, subsystem: &str, message: &str) {
        self.personal.record_log(level, subsystem, message);
    }

    /// Reports the screen as it is now, after the device was turned, folded, or its
    /// screen went on or off.
    pub fn set_screen(&self, display: DisplaySpec, active: bool) -> Result<(), String> {
        self.personal.set_screen(display, active)
    }

    pub fn complete_screenshot(
        &self,
        request_id: u64,
        result: Result<(u32, u32, Vec<u8>), String>,
    ) {
        self.bridge.complete_screenshot(request_id, result);
    }

    pub fn complete_ui_tree(&self, request_id: u64, result: Result<UiTreeResponse, String>) {
        self.bridge.complete_ui_tree(request_id, result);
    }

    pub fn complete_ui_action(&self, request_id: u64, result: Result<(), String>) {
        self.bridge.complete_ui_action(request_id, result);
    }

    pub fn complete_command_exec(
        &self,
        request_id: u64,
        result: Result<RemoteCommandResult, String>,
    ) {
        self.bridge.complete_command_exec(request_id, result);
    }

    pub fn push_otp(&self, code: String, sender: Option<String>) -> Result<usize, String> {
        self.rt
            .handle()
            .block_on(self.personal.push_otp(code, sender))
    }

    pub fn push_otp_confirmed(
        &self,
        code: String,
        sender: Option<String>,
    ) -> Result<OtpDeliveryReport, String> {
        self.rt
            .handle()
            .block_on(self.personal.push_otp_confirmed(code, sender))
    }

    /// Publishes a privacy-first, metadata-only cross-device notification to currently connected
    /// `PersonalSpace` peers. Sanitizes fields and never persists or logs verbatim metadata.
    pub fn publish_device_notification(
        &self,
        notification: DeviceNotification,
    ) -> Result<(), String> {
        self.personal.publish_device_notification(notification)
    }

    /// Dismisses a previously published cross-device notification on currently connected
    /// `PersonalSpace` peers.
    pub fn dismiss_device_notification(
        &self,
        dismiss: DeviceNotificationDismiss,
    ) -> Result<(), String> {
        self.personal.dismiss_device_notification(dismiss)
    }

    pub fn personal_handle(&self) -> MobileSpace {
        self.personal.clone()
    }

    pub fn runtime_handle(&self) -> Handle {
        self.rt.handle().clone()
    }

    pub fn space(&self) -> PersonalSpace {
        self.personal.space()
    }

    pub fn identity(&self) -> NodeIdentity {
        self.personal.identity()
    }
}

fn spawn_shelf_watchdog(
    rt: &Handle,
    ui: Arc<OrderedMutex<MobileUiStore>>,
    events: Arc<OrderedEventQueue>,
    payload_id: u64,
    attempt: u64,
    mut seen_progress_seq: u64,
    timeout: Duration,
) {
    rt.spawn(async move {
        loop {
            tokio::time::sleep(timeout).await;
            let outcome = {
                let Ok(mut store) = ui.lock() else {
                    break;
                };
                let poll = store.poll_shelf_watchdog(
                    payload_id,
                    attempt,
                    seen_progress_seq,
                    "接收超时，请检查连接后点击重试",
                );
                if let ShelfWatchdogPoll::Stalled(ref notice) = poll {
                    let snap = store.next_snapshot();
                    events.enqueue_snapshot(&snap);
                    events.enqueue_sideband(notice);
                }
                poll
            };
            match outcome {
                ShelfWatchdogPoll::Continue(next_seq) => {
                    seen_progress_seq = next_seq;
                }
                ShelfWatchdogPoll::Done | ShelfWatchdogPoll::Stalled(_) => break,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, Weak};

    use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceRole, DisplaySpec, Platform};

    use super::*;

    type TestEventCb = Arc<dyn Fn(&Value) + Send + Sync>;

    #[derive(Default)]
    struct TestSink {
        events: Mutex<Vec<Value>>,
        on_event: Mutex<Option<TestEventCb>>,
    }

    impl std::fmt::Debug for TestSink {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("TestSink").finish_non_exhaustive()
        }
    }

    impl MobileHostSink for TestSink {
        fn on_ui_event(&self, payload: &Value) {
            self.events.lock().expect("events").push(payload.clone());
            if let Some(cb) = self.on_event.lock().expect("cb").clone() {
                cb(payload);
            }
        }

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
    }

    fn temp_inbox(label: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "unbezel-mobile-test-{label}-{}-{}",
            std::process::id(),
            NEXT_ENGINE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let inbox = root.join("inbox");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&inbox).expect("create temp inbox");
        (root, inbox)
    }

    #[test]
    fn dropping_engine_releases_platform_bridge_without_arc_cycle() {
        let sink = Arc::new(TestSink::default());
        let (root, inbox) = temp_inbox("arc-drop");
        let device = DeviceInfo::new(
            DeviceId::new("test-mobile"),
            "Test Phone".to_owned(),
            Platform::Android,
            DeviceRole::Pocket,
            DisplaySpec::from_diagonal_inches(1080, 2400, 6.5, 3.0),
            DeviceCapabilities::mobile_pocket(),
        );

        let (engine, summary) = MobileEngine::start(
            MobileEngineConfig {
                local_device: device,
                inbox_dir: inbox,
                bridge: MobileBridgeConfig {
                    platform_label: "Test",
                    log_lazy_clipboard_offer: false,
                    screenshot_timeout_message: "timeout",
                },
                ui: MobileUiConfig::android(),
                startup_log: "ready {fp}".to_owned(),
            },
            sink,
        )
        .expect("start mobile engine");

        assert!(summary.engine_id > 0);
        let weak_bridge: Weak<MobilePlatformBridge> = Arc::downgrade(&engine.bridge);
        assert!(weak_bridge.upgrade().is_some());

        drop(engine);
        assert!(
            weak_bridge.upgrade().is_none(),
            "MobilePlatformBridge must drop cleanly with no Arc cycle"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ordered_snapshots_never_deadlock_on_reentrant_callback() {
        let sink = Arc::new(TestSink::default());
        let (root, inbox) = temp_inbox("reentrant");
        let device = DeviceInfo::new(
            DeviceId::new("test-reentrant"),
            "Test iPhone".to_owned(),
            Platform::Ios,
            DeviceRole::Pocket,
            DisplaySpec::from_diagonal_inches(1080, 2400, 6.5, 3.0),
            DeviceCapabilities::mobile_pocket(),
        );

        let (engine, _) = MobileEngine::start(
            MobileEngineConfig {
                local_device: device,
                inbox_dir: inbox,
                bridge: MobileBridgeConfig {
                    platform_label: "Test",
                    log_lazy_clipboard_offer: false,
                    screenshot_timeout_message: "timeout",
                },
                ui: MobileUiConfig::ios(),
                startup_log: "ready {fp}".to_owned(),
            },
            Arc::clone(&sink) as Arc<dyn MobileHostSink>,
        )
        .expect("start engine");

        let engine = Arc::new(engine);
        let eng_for_cb = Arc::downgrade(&engine);
        *sink.on_event.lock().expect("cb") = Some(Arc::new(move |val| {
            if val.get("type").and_then(Value::as_str) == Some("ui_snapshot") {
                // Reentrant call back into engine from host callback must never deadlock.
                let _ = eng_for_cb
                    .upgrade()
                    .expect("engine alive during dispatch")
                    .snapshot_value();
            }
        }));

        engine
            .dispatch_action(r#"{"action":"table_set_message","circle":null,"message":"hi"}"#)
            .expect("dispatch message");
        engine
            .dispatch_action(r#"{"action":"clear_personal_message"}"#)
            .expect("clear message");

        engine.shutdown();
        let events = sink.events.lock().expect("events");
        let versions: Vec<u64> = events
            .iter()
            .filter(|v| v.get("type").and_then(Value::as_str) == Some("ui_snapshot"))
            .filter_map(|v| v["snapshot"]["snapshot_version"].as_u64())
            .collect();
        assert!(versions.len() >= 2);
        assert!(
            versions.windows(2).all(|w| w[0] < w[1]),
            "snapshot_version must arrive strictly increasing: {versions:?}"
        );
        drop(events);
        let weak = Arc::downgrade(&engine);
        drop(engine);
        assert!(
            weak.upgrade().is_none(),
            "callback must not retain the runtime"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shelf_watchdog_survives_continuous_progress_and_fires_when_stalled() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test rt");
        let sink = Arc::new(TestSink::default());
        let events = OrderedEventQueue::start(99, Arc::clone(&sink) as Arc<dyn MobileHostSink>);
        let ui = Arc::new(OrderedMutex::new(
            MobileUiStore::with_engine_id(MobileUiConfig::ios(), "SELF".into(), 99),
            LockRank::MOBILE_UI,
            "MobileEngine::test_ui",
        ));

        let (pid, attempt, seq) = {
            let mut store = ui.lock().unwrap();
            store.apply_runtime_event(&json!({
                "type": "personal",
                "event": "roster",
                "joined": true,
                "blocked": false,
                "pairing": false,
                "remaining": 0,
                "pending": null,
                "updates": null,
                "members": [{
                    "fingerprint": "fp-1",
                    "name": "Mac",
                    "platform": "macos",
                    "code": "AAAA-1111",
                    "paused": false,
                    "input": true,
                    "route": "route-1",
                    "id": "mac-1"
                }]
            }));
            store.apply_runtime_event(&json!({
                "type": "personal",
                "event": "offer",
                "route": "route-1",
                "token": 77,
                "source": "Mac",
                "name": "huge.iso",
                "bytes": 1_073_741_824,
                "count": 1
            }));
            store
                .prepare_action(MobileAction::TakeShelf { payload_id: 77 })
                .shelf_watchdog
                .expect("watchdog token")
        };

        rt.block_on(async {
            spawn_shelf_watchdog(
                &Handle::current(),
                Arc::clone(&ui),
                Arc::clone(&events),
                pid,
                attempt,
                seq,
                Duration::from_millis(60),
            );
            // Send continuous progress for 150ms (> 2x timeout): must stay receiving!
            for step in 1..=5u64 {
                tokio::time::sleep(Duration::from_millis(30)).await;
                let mut store = ui.lock().unwrap();
                store.apply_runtime_event(&json!({
                    "type": "personal",
                    "event": "shelf_progress",
                    "token": 77,
                    "bytes": step * 10_000_000
                }));
                assert!(
                    store.snapshot().files.parked_items[0].receiving,
                    "healthy progressing transfer must not time out at step {step}"
                );
            }
            // Now stall for > 2x timeout -> watchdog must flip receiving=false and set error.
            tokio::time::sleep(Duration::from_millis(160)).await;
            let snap = ui.lock().unwrap().snapshot();
            assert!(!snap.files.parked_items[0].receiving);
            assert_eq!(snap.files.parked_items[0].action_label, "重试");
        });
        events.close_and_join();
    }

    #[test]
    fn device_notification_publish_and_dismiss_validate_and_inbound_events_are_safely_ignored() {
        let sink = Arc::new(TestSink::default());
        let (root, inbox) = temp_inbox("device-notify");
        let device = DeviceInfo::new(
            DeviceId::new("test-notify-phone"),
            "Test Phone".to_owned(),
            Platform::Android,
            DeviceRole::Pocket,
            DisplaySpec::from_diagonal_inches(1080, 2400, 6.5, 3.0),
            DeviceCapabilities::mobile_pocket(),
        );

        let (engine, _) = MobileEngine::start(
            MobileEngineConfig {
                local_device: device,
                inbox_dir: inbox,
                bridge: MobileBridgeConfig {
                    platform_label: "Test",
                    log_lazy_clipboard_offer: false,
                    screenshot_timeout_message: "timeout",
                },
                ui: MobileUiConfig::android(),
                startup_log: "ready {fp}".to_owned(),
            },
            sink,
        )
        .expect("start engine");

        let valid = DeviceNotification {
            notification_id: "and-0123456789abcdef0123456789abcdef".to_owned(),
            app_id: "com.tencent.mm".to_owned(),
            app_name: "微信".to_owned(),
            unread_count: Some(2),
            summary: None,
            kind: unbezel_proto::NotificationKind::AppAlert,
            timestamp_ms: 1_765_000_000_000,
        };
        assert!(engine.publish_device_notification(valid).is_ok());

        let invalid = DeviceNotification {
            notification_id: "   ".to_owned(),
            app_id: "com.tencent.mm".to_owned(),
            app_name: "微信".to_owned(),
            unread_count: None,
            summary: None,
            kind: unbezel_proto::NotificationKind::AppAlert,
            timestamp_ms: 1_765_000_000_000,
        };
        assert!(engine.publish_device_notification(invalid).is_err());

        let valid_dismiss = DeviceNotificationDismiss::by_id(
            "and-0123456789abcdef0123456789abcdef",
            Some("com.tencent.mm".to_owned()),
            1_765_000_001_000,
        );
        assert!(engine.dismiss_device_notification(valid_dismiss).is_ok());
        assert!(
            engine
                .dismiss_device_notification(DeviceNotificationDismiss::default())
                .is_err()
        );

        // Inbound desktop notifications must be safely ignored by mobile UI projection without
        // panicking, mutating snapshot state, or logging raw app metadata.
        let mut store = MobileUiStore::with_engine_id(MobileUiConfig::android(), "SELF".into(), 1);
        let (changed_post, sidebands_post) = store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "device_notification",
            "route": "route-mac",
            "source": "mac-studio",
            "source_name": "Mac Studio",
            "notification": {
                "notification_id": "desk-com.tinyspeck.slackmacgap",
                "app_id": "com.tinyspeck.slackmacgap",
                "app_name": "Slack",
                "unread_count": 3,
                "summary": null,
                "kind": "app_badge",
                "timestamp_ms": 1_765_000_002_000u64
            }
        }));
        assert!(!changed_post);
        assert!(sidebands_post.is_empty());

        let (changed_dismiss, sidebands_dismiss) = store.apply_runtime_event(&json!({
            "type": "personal",
            "event": "device_notification_dismiss",
            "route": "route-mac",
            "source": "mac-studio",
            "dismiss": {
                "notification_id": null,
                "app_id": "com.tinyspeck.slackmacgap",
                "timestamp_ms": 1_765_000_003_000u64
            }
        }));
        assert!(!changed_dismiss);
        assert!(sidebands_dismiss.is_empty());

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }
}
