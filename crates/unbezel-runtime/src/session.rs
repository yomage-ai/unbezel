use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::{
    sync::mpsc,
    time::{self, MissedTickBehavior},
};
use unbezel_core::{
    Alignment, DeskEngine, EngineConfig, EngineEffect, EngineInput, PlacedDevice, SpaceLayout,
};
use unbezel_platform::{
    ClipboardBackend, EdgeCatcher, InputCapture, InputInjector, PlatformBundle, PlatformEvent,
};
use unbezel_proto::{
    ControlMessage, DatagramFrame, DeviceInfo, Edge, FileEntry, FocusState, PayloadId,
    PayloadOffer, ShelfItem,
};
use unbezel_transport::{PeerSession, ReceivedBulkPayload};

/// Configuration for a live two-peer Desk Space runtime.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Side of the local display where the remote peer sits physically.
    pub remote_side: Edge,
    /// Alignment along the shared physical seam (default: bottom-aligned on desk).
    pub alignment: Alignment,
    /// Directory where incoming Spatial Shelf files land atomically after BLAKE3 verification.
    pub inbox_dir: PathBuf,
    /// Whether to poll local OS clipboard changes periodically (150ms).
    pub poll_local_clipboard: bool,
    /// Heartbeat transmission interval.
    pub heartbeat_interval: Duration,
    /// Engine tuning (edge resistance, keymap, heartbeat timeout).
    pub engine_config: EngineConfig,
}

impl RuntimeConfig {
    pub fn new(remote_side: Edge, inbox_dir: PathBuf) -> Self {
        Self {
            remote_side,
            alignment: Alignment::End,
            inbox_dir,
            poll_local_clipboard: true,
            heartbeat_interval: Duration::from_millis(100),
            engine_config: EngineConfig::default(),
        }
    }
}

/// External commands controlling a running [`LivePeerRuntime`].
#[derive(Debug, Clone)]
pub enum RuntimeCommand {
    FocusPeer,
    FocusLocal,
    EmergencyEscape,
    PublishLocalClipboardNow,
    RequestRemoteClipboardPaste { mime_type: String },
    DropFilesToEdge { edge: Edge, paths: Vec<PathBuf> },
    TakeShelfItem { payload_id: PayloadId },
    Shutdown,
}

/// Structured notifications emitted by [`LivePeerRuntime`] for CLI logging and automated verification.
#[derive(Debug, Clone)]
pub enum RuntimeNotification {
    FocusChanged(FocusState),
    ClipboardOfferReceived(PayloadOffer),
    ClipboardMaterialized {
        offer_id: PayloadId,
        mime_type: String,
        bytes_len: usize,
        blake3_hex: String,
        elapsed: Duration,
    },
    ShelfParked(ShelfItem),
    ShelfFileReceived {
        payload_id: PayloadId,
        relative_path: String,
        saved_path: PathBuf,
        bytes_transferred: u64,
        blake3_hex: String,
        elapsed: Duration,
    },
    Warning(String),
    Disconnected(String),
}

/// Async handle to send commands and receive notifications from a running [`LivePeerRuntime`].
#[derive(Debug)]
pub struct LivePeerHandle {
    cmd_tx: mpsc::UnboundedSender<RuntimeCommand>,
    pub notifications: mpsc::UnboundedReceiver<RuntimeNotification>,
    task: tokio::task::JoinHandle<()>,
}

impl LivePeerHandle {
    pub fn send(&self, cmd: RuntimeCommand) -> Result<(), String> {
        self.cmd_tx
            .send(cmd)
            .map_err(|_| "runtime already shut down".to_owned())
    }

    pub async fn shutdown(self) {
        let _ = self.cmd_tx.send(RuntimeCommand::Shutdown);
        let _ = self.task.await;
    }
}

/// Live orchestrator combining `DeskEngine`, `PeerSession`, and `PlatformBundle`.
pub struct LivePeerRuntime {
    local_device: DeviceInfo,
    remote_device: DeviceInfo,
    engine: DeskEngine,
    effects_buf: Vec<EngineEffect>,
    session: PeerSession,
    capture: Arc<dyn InputCapture>,
    injector: Arc<dyn InputInjector>,
    clipboard: Arc<dyn ClipboardBackend>,
    edge_catcher: Arc<dyn EdgeCatcher>,
    config: RuntimeConfig,
    origin: Instant,
    datagram_seq: u32,
    last_clipboard_seq: u64,
    staged_files: HashMap<PayloadId, Vec<(String, PathBuf)>>,
    notify_tx: mpsc::UnboundedSender<RuntimeNotification>,
}

impl std::fmt::Debug for LivePeerRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LivePeerRuntime")
            .field("local", &self.local_device.id)
            .field("remote", &self.remote_device.id)
            .field("focus", self.engine.focus())
            .finish_non_exhaustive()
    }
}

impl LivePeerRuntime {
    /// Spawns a live peer runtime onto the current Tokio runtime.
    pub fn spawn(
        local_device: DeviceInfo,
        session: PeerSession,
        platform: PlatformBundle,
        config: RuntimeConfig,
    ) -> Result<LivePeerHandle, String> {
        let remote_device = session.remote_device().clone();
        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(local_device.clone(), 0.0, 0.0))
            .map_err(|e| e.to_string())?;
        layout
            .place_relative(
                remote_device.clone(),
                &local_device.id,
                config.remote_side,
                config.alignment,
            )
            .map_err(|e| e.to_string())?;

        let mut engine = DeskEngine::new(
            local_device.id.clone(),
            layout,
            config.engine_config.clone(),
        )
        .map_err(|e| e.to_string())?;
        engine.handle(EngineInput::PeerConnected {
            device: remote_device.id.clone(),
            now_ms: 0,
        });

        let PlatformBundle {
            capture,
            injector,
            clipboard,
            edge_catcher,
            events: std_events_rx,
        } = platform;

        // Bridge blocking std::sync::mpsc receiver from OS hook thread to async Tokio channel.
        let (plat_tx, plat_rx) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("unbezel-event-bridge".to_owned())
            .spawn(move || {
                while let Ok(ev) = std_events_rx.recv() {
                    if plat_tx.send(ev).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawn event bridge thread failed: {e}"))?;

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();

        let runtime = Self {
            local_device,
            remote_device,
            engine,
            effects_buf: Vec::with_capacity(32),
            session,
            capture,
            injector,
            clipboard,
            edge_catcher,
            config,
            origin: Instant::now(),
            datagram_seq: 0,
            last_clipboard_seq: 0,
            staged_files: HashMap::new(),
            notify_tx,
        };

        let task = tokio::spawn(runtime.run_loop(plat_rx, cmd_rx));

        Ok(LivePeerHandle {
            cmd_tx,
            notifications: notify_rx,
            task,
        })
    }

    async fn run_loop(
        mut self,
        mut plat_rx: mpsc::UnboundedReceiver<PlatformEvent>,
        mut cmd_rx: mpsc::UnboundedReceiver<RuntimeCommand>,
    ) {
        let mut hb_tick = time::interval(self.config.heartbeat_interval);
        hb_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let (bulk_tx, mut bulk_rx) = mpsc::unbounded_channel();
        let bulk_task = spawn_bulk_receiver(
            self.session.clone(),
            self.config.inbox_dir.clone(),
            bulk_tx,
        );

        let disconnect_reason = loop {
            tokio::select! {
                Some(ev) = plat_rx.recv() => {
                    self.handle_platform_event(ev).await;
                }
                Some(cmd) = cmd_rx.recv() => {
                    if self.handle_command(cmd).await {
                        break "shutdown".to_owned();
                    }
                }
                dg = self.session.recv_datagram() => {
                    match dg {
                        Ok(frame) => self.handle_incoming_datagram(frame),
                        Err(e) => break format!("datagram channel closed: {e}"),
                    }
                }
                ctrl = self.session.recv_control() => {
                    match ctrl {
                        Ok(Some(msg)) => self.handle_incoming_control(msg).await,
                        Ok(None) => break "peer closed control stream".to_owned(),
                        Err(e) => break format!("control stream error: {e}"),
                    }
                }
                Some(bulk) = bulk_rx.recv() => {
                    self.handle_received_bulk(bulk);
                }
                _ = hb_tick.tick() => {
                    if let Err(reason) = self.handle_heartbeat_tick().await {
                        break reason;
                    }
                }
            }
        };

        bulk_task.abort();
        self.cleanup_on_disconnect(&disconnect_reason).await;
    }

    async fn handle_platform_event(&mut self, event: PlatformEvent) {
        match event {
            PlatformEvent::PointerMove {
                x_px,
                y_px,
                dx_px,
                dy_px,
                now_ms,
            } => {
                self.dispatch_engine(EngineInput::LocalPointerMove {
                    x_px,
                    y_px,
                    dx_px,
                    dy_px,
                    now_ms,
                })
                .await;
            }
            PlatformEvent::PointerDelta {
                dx_px,
                dy_px,
                now_ms,
            } => {
                self.dispatch_engine(EngineInput::RemotePointerDelta {
                    dx_px,
                    dy_px,
                    now_ms,
                })
                .await;
            }
            PlatformEvent::Scroll { dx, dy, .. } => {
                if self.engine.focus().is_remote() {
                    self.datagram_seq = self.datagram_seq.wrapping_add(1);
                    let _ = self.session.send_datagram(&DatagramFrame::Scroll {
                        seq: self.datagram_seq,
                        dx,
                        dy,
                    });
                }
            }
            PlatformEvent::Key {
                code,
                state,
                now_ms,
            } => {
                self.dispatch_engine(EngineInput::LocalKey {
                    code,
                    state,
                    now_ms,
                })
                .await;
            }
            PlatformEvent::MouseButton { button, state } => {
                self.dispatch_engine(EngineInput::LocalMouseButton { button, state })
                    .await;
            }
            PlatformEvent::ForegroundApp {
                app_name,
                fullscreen,
            } => {
                let local_id = self.local_device.id.clone();
                self.dispatch_engine(EngineInput::SetFullscreen {
                    device: local_id.clone(),
                    fullscreen,
                })
                .await;
                self.dispatch_engine(EngineInput::SetForegroundApp {
                    device: local_id.clone(),
                    app_name: app_name.clone(),
                })
                .await;
                let _ = self
                    .session
                    .send_control(&ControlMessage::ForegroundAppChanged {
                        device: local_id,
                        app_name,
                    })
                    .await;
            }
            PlatformEvent::ClipboardChanged {
                mime_types,
                total_bytes,
            } => {
                self.dispatch_engine(EngineInput::LocalClipboardChanged {
                    mime_types,
                    total_bytes,
                })
                .await;
            }
            PlatformEvent::EdgeFilesDropped {
                edge,
                paths,
                now_ms,
            } => {
                self.stage_and_park_files(edge, paths, now_ms).await;
            }
        }
    }

    async fn handle_command(&mut self, cmd: RuntimeCommand) -> bool {
        let now_ms = self.now_ms();
        match cmd {
            RuntimeCommand::FocusPeer => {
                let target = self.remote_device.id.clone();
                self.dispatch_engine(EngineInput::FocusDevice { target, now_ms })
                    .await;
            }
            RuntimeCommand::FocusLocal => {
                let target = self.local_device.id.clone();
                self.dispatch_engine(EngineInput::FocusDevice { target, now_ms })
                    .await;
            }
            RuntimeCommand::EmergencyEscape => {
                self.dispatch_engine(EngineInput::EmergencyEscape { now_ms })
                    .await;
            }
            RuntimeCommand::PublishLocalClipboardNow => {
                self.poll_and_publish_clipboard(true).await;
            }
            RuntimeCommand::RequestRemoteClipboardPaste { mime_type } => {
                let requester = self.local_device.id.clone();
                self.dispatch_engine(EngineInput::RequestClipboardPaste {
                    requester,
                    mime_type,
                })
                .await;
            }
            RuntimeCommand::DropFilesToEdge { edge, paths } => {
                self.stage_and_park_files(edge, paths, now_ms).await;
            }
            RuntimeCommand::TakeShelfItem { payload_id } => {
                let target = self.local_device.id.clone();
                let _ = self
                    .session
                    .send_control(&ControlMessage::ShelfTake { payload_id, target })
                    .await;
            }
            RuntimeCommand::Shutdown => return true,
        }
        false
    }

    fn handle_incoming_datagram(&self, frame: DatagramFrame) {
        match frame {
            DatagramFrame::PointerDelta { dx, dy, .. } => {
                let _ = self.injector.move_delta(dx, dy);
            }
            DatagramFrame::PointerWarp { x_px, y_px, .. } => {
                let _ = self.injector.warp_absolute(x_px, y_px);
            }
            DatagramFrame::Scroll { dx, dy, .. } => {
                let _ = self.injector.scroll(dx, dy);
            }
            DatagramFrame::Ping { seq, sent_at_us } => {
                let _ = self
                    .session
                    .send_datagram(&DatagramFrame::Pong { seq, sent_at_us });
            }
            DatagramFrame::Pong { .. } => {}
        }
    }

    async fn handle_incoming_control(&mut self, msg: ControlMessage) {
        let now_ms = self.now_ms();
        let remote_id = self.remote_device.id.clone();
        match msg {
            ControlMessage::Heartbeat { sent_at_ms } => {
                self.dispatch_engine(EngineInput::HeartbeatReceived {
                    device: remote_id,
                    now_ms,
                })
                .await;
                let _ = self
                    .session
                    .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                    .await;
            }
            ControlMessage::HeartbeatAck { .. } => {
                self.dispatch_engine(EngineInput::HeartbeatReceived {
                    device: remote_id,
                    now_ms,
                })
                .await;
            }
            ControlMessage::FocusEnter {
                entry_x_px,
                entry_y_px,
                ..
            } => {
                let _ = self.injector.warp_absolute(entry_x_px, entry_y_px);
            }
            ControlMessage::FocusLeave { .. } | ControlMessage::ReleaseAllInputs => {
                let _ = self.injector.release_all();
            }
            ControlMessage::Key { code, state } => {
                let _ = self.injector.key(code, state);
            }
            ControlMessage::MouseButton { button, state } => {
                let _ = self.injector.mouse_button(button, state);
            }
            ControlMessage::ForegroundAppChanged { device, app_name } => {
                self.dispatch_engine(EngineInput::SetForegroundApp { device, app_name })
                    .await;
            }
            ControlMessage::ClipboardOffer(offer) => {
                let _ = self.clipboard.advertise_remote_lazy(&offer);
                let _ = self
                    .notify_tx
                    .send(RuntimeNotification::ClipboardOfferReceived(offer.clone()));
                self.dispatch_engine(EngineInput::RemoteClipboardOffer(offer))
                    .await;
            }
            ControlMessage::ClipboardFetchRequest {
                offer_id,
                mime_type,
            } => {
                self.serve_clipboard_fetch(offer_id, mime_type);
            }
            ControlMessage::ShelfPark(item) => {
                let _ = self.edge_catcher.set_active_edge(Some(item.origin_edge.opposite()), 1);
                let _ = self.notify_tx.send(RuntimeNotification::ShelfParked(item));
            }
            ControlMessage::ShelfTake { payload_id, .. } => {
                self.serve_shelf_take(payload_id);
            }
            ControlMessage::Hello { .. }
            | ControlMessage::ShelfClear
            | ControlMessage::StreamRouteUpdate(_) => {}
        }
    }

    fn handle_received_bulk(&mut self, bulk: ReceivedBulkPayload) {
        match bulk {
            ReceivedBulkPayload::Clipboard {
                offer_id,
                mime_type,
                bytes,
                blake3_hex,
                elapsed,
            } => {
                if let Err(e) = self.clipboard.write_local_bytes(&mime_type, &bytes) {
                    let _ = self.notify_tx.send(RuntimeNotification::Warning(format!(
                        "write clipboard failed: {e}"
                    )));
                }
                if let Ok(Some(meta)) = self.clipboard.read_local_meta() {
                    self.last_clipboard_seq = meta.sequence;
                }
                let _ = self
                    .notify_tx
                    .send(RuntimeNotification::ClipboardMaterialized {
                        offer_id,
                        mime_type,
                        bytes_len: bytes.len(),
                        blake3_hex,
                        elapsed,
                    });
            }
            ReceivedBulkPayload::ShelfFile {
                payload_id,
                relative_path,
                saved_path,
                bytes_transferred,
                blake3_hex,
                elapsed,
            } => {
                let _ = self.edge_catcher.set_active_edge(None, 0);
                let _ = self
                    .notify_tx
                    .send(RuntimeNotification::ShelfFileReceived {
                        payload_id,
                        relative_path,
                        saved_path,
                        bytes_transferred,
                        blake3_hex,
                        elapsed,
                    });
            }
        }
    }

    async fn handle_heartbeat_tick(&mut self) -> Result<(), String> {
        let now_ms = self.now_ms();
        self.session
            .send_control(&ControlMessage::Heartbeat { sent_at_ms: now_ms })
            .await
            .map_err(|e| format!("heartbeat send failed: {e}"))?;

        self.dispatch_engine(EngineInput::Tick { now_ms }).await;

        if self.config.poll_local_clipboard {
            self.poll_and_publish_clipboard(false).await;
        }
        Ok(())
    }

    async fn poll_and_publish_clipboard(&mut self, force: bool) {
        if let Ok(Some(meta)) = self.clipboard.read_local_meta()
            && (force || meta.sequence != self.last_clipboard_seq)
        {
            self.last_clipboard_seq = meta.sequence;
            self.dispatch_engine(EngineInput::LocalClipboardChanged {
                mime_types: meta.mime_types,
                total_bytes: meta.total_bytes,
            })
            .await;
        }
    }

    async fn stage_and_park_files(&mut self, edge: Edge, paths: Vec<PathBuf>, now_ms: u64) {
        let mut entries = Vec::new();
        let mut staged = Vec::new();

        for path in paths {
            let Ok(meta) = tokio::fs::metadata(&path).await else {
                continue;
            };
            if meta.is_dir() {
                continue;
            }
            let rel_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file.bin")
                .to_owned();
            entries.push(FileEntry {
                relative_path: rel_name.clone(),
                size_bytes: meta.len(),
                is_dir: false,
            });
            staged.push((rel_name, path));
        }

        if entries.is_empty() {
            return;
        }

        self.engine.handle_into(
            EngineInput::EdgeShelfDrop {
                edge,
                entries,
                now_ms,
            },
            &mut self.effects_buf,
        );

        let emitted: Vec<EngineEffect> = self.effects_buf.drain(..).collect();
        for effect in emitted {
            if let EngineEffect::BroadcastControl {
                message: ControlMessage::ShelfPark(ref item),
            } = effect
            {
                self.staged_files.insert(item.offer.id, staged.clone());
            }
            self.execute_effect(effect).await;
        }
    }

    fn serve_clipboard_fetch(&self, offer_id: PayloadId, mime_type: String) {
        let clipboard = Arc::clone(&self.clipboard);
        let session = self.session.clone();
        let notify = self.notify_tx.clone();
        tokio::spawn(async move {
            let bytes = match tokio::task::spawn_blocking(move || {
                clipboard.read_local_bytes(&mime_type).map(|b| (mime_type, b))
            })
            .await
            {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => {
                    let _ = notify.send(RuntimeNotification::Warning(format!(
                        "read local clipboard failed: {e}"
                    )));
                    return;
                }
                Err(e) => {
                    let _ = notify.send(RuntimeNotification::Warning(format!(
                        "clipboard worker join failed: {e}"
                    )));
                    return;
                }
            };
            if let Err(e) = session
                .send_clipboard_bulk(offer_id, bytes.0, &bytes.1)
                .await
            {
                let _ = notify.send(RuntimeNotification::Warning(format!(
                    "clipboard bulk send failed: {e}"
                )));
            }
        });
    }

    fn serve_shelf_take(&mut self, payload_id: PayloadId) {
        let Some(files) = self.staged_files.remove(&payload_id) else {
            return;
        };
        let session = self.session.clone();
        let notify = self.notify_tx.clone();
        tokio::spawn(async move {
            for (rel_path, src_path) in files {
                if let Err(e) = session
                    .send_shelf_file_bulk(payload_id, rel_path, &src_path)
                    .await
                {
                    let _ = notify.send(RuntimeNotification::Warning(format!(
                        "shelf file send failed: {e}"
                    )));
                }
            }
        });
    }

    async fn dispatch_engine(&mut self, input: EngineInput) {
        self.engine.handle_into(input, &mut self.effects_buf);
        let emitted: Vec<EngineEffect> = self.effects_buf.drain(..).collect();
        for effect in emitted {
            self.execute_effect(effect).await;
        }
    }

    async fn execute_effect(&self, effect: EngineEffect) {
        match effect {
            EngineEffect::CaptureLocalInput { lock_cursor } => {
                let _ = self.capture.set_capture_locked(lock_cursor);
            }
            EngineEffect::ReleaseLocalInput {
                warp_x_px,
                warp_y_px,
            } => {
                let _ = self.capture.release_and_warp(warp_x_px, warp_y_px);
            }
            EngineEffect::SendDatagram { frame, .. } => {
                let _ = self.session.send_datagram(&frame);
            }
            EngineEffect::SendControl { message, .. }
            | EngineEffect::BroadcastControl { message } => {
                let _ = self.session.send_control(&message).await;
            }
            EngineEffect::FocusChanged(state) => {
                let _ = self
                    .notify_tx
                    .send(RuntimeNotification::FocusChanged(state));
            }
            EngineEffect::FetchClipboardPayload {
                offer_id,
                mime_type,
                ..
            } => {
                let _ = self
                    .session
                    .send_control(&ControlMessage::ClipboardFetchRequest {
                        offer_id,
                        mime_type,
                    })
                    .await;
            }
            EngineEffect::ShelfUpdated { count } => {
                let edge = if count > 0 {
                    Some(self.config.remote_side)
                } else {
                    None
                };
                let _ = self.edge_catcher.set_active_edge(edge, count);
            }
            EngineEffect::DiagnosticWarning(msg) => {
                let _ = self.notify_tx.send(RuntimeNotification::Warning(msg));
            }
        }
    }

    async fn cleanup_on_disconnect(&mut self, reason: &str) {
        let _ = self.injector.release_all();
        let now_ms = self.now_ms();
        let remote_id = self.remote_device.id.clone();
        self.dispatch_engine(EngineInput::PeerDisconnected {
            device: remote_id,
            now_ms,
        })
        .await;
        let _ = self.capture.set_capture_locked(false);
        let _ = self
            .notify_tx
            .send(RuntimeNotification::Disconnected(reason.to_owned()));
    }

    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }
}

fn spawn_bulk_receiver(
    session: PeerSession,
    inbox_dir: PathBuf,
    tx: mpsc::UnboundedSender<ReceivedBulkPayload>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok(payload) = session.accept_typed_bulk(&inbox_dir).await {
            if tx.send(payload).is_err() {
                break;
            }
        }
    })
}
