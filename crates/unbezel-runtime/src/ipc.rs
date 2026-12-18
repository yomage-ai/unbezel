//! Shared local loopback JSON-RPC IPC server and client for controlling a running `unbezel` daemon
//! (either `unbezel-cli run` or the desktop GUI `unbezel-app`).
//!
//! Uses `127.0.0.1:<port>` with a per-session random bearer token persisted to
//! `~/.unbezel/control.json`, working identically across macOS, Windows, and Linux.

use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{RwLock, mpsc, oneshot},
};
use unbezel_proto::{
    AgentAction, AgentStateSnapshot, DeviceId, DeviceInfo, FocusState, ImageFormat,
    ScreenCaptureRequest, ScreenRegion,
};

use crate::{
    agent_exec::execute_agent_action,
    hub::{DeskHubClient, HubCommand},
    session::{LiveControlClient, PlatformServices, RuntimeCommand},
};

/// Connection descriptor persisted to `~/.unbezel/control.json` while a daemon or GUI app is active.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlEndpointInfo {
    pub host: String,
    pub port: u16,
    pub token: String,
    pub pid: u32,
    pub local_id: String,
    pub allow_agent: bool,
}

/// Request forwarded from the loopback IPC server to a hosting GUI application backend.
#[derive(Debug)]
pub struct AppIpcRequest {
    pub command: IpcCommand,
    pub reply: oneshot::Sender<Result<Value, String>>,
}

/// Shared daemon state accessed by incoming local IPC requests.
#[derive(Debug)]
pub struct DaemonControlState {
    pub local_device: RwLock<DeviceInfo>,
    pub allow_agent: AtomicBool,
    pub services: RwLock<Option<PlatformServices>>,
    pub active_peer: RwLock<Option<LiveControlClient>>,
    pub active_hub: RwLock<Option<DeskHubClient>>,
    pub app_ipc: RwLock<Option<mpsc::UnboundedSender<AppIpcRequest>>>,
}

impl DaemonControlState {
    pub fn new(
        local_device: DeviceInfo,
        allow_agent: bool,
        services: Option<PlatformServices>,
    ) -> Self {
        Self {
            local_device: RwLock::new(local_device),
            allow_agent: AtomicBool::new(allow_agent),
            services: RwLock::new(services),
            active_peer: RwLock::new(None),
            active_hub: RwLock::new(None),
            app_ipc: RwLock::new(None),
        }
    }
}

/// Incoming local IPC command payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcCommand {
    Peers,
    State {
        target: String,
    },
    Screenshot {
        target: String,
        region: Option<ScreenRegion>,
        max_width: Option<u32>,
    },
    Action {
        target: String,
        action: AgentAction,
    },
    Focus {
        target: String,
    },
    Escape,
    PasteClipboard {
        mime_type: String,
    },
    Status,
    Discovered,
    StartListen {
        port: Option<u16>,
    },
    Connect {
        target: String,
    },
    Disconnect {
        device_id: String,
    },
    SetLayout {
        device_id: String,
        edge: Option<String>,
        origin_x_mm: Option<f32>,
        origin_y_mm: Option<f32>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct IpcRequest {
    token: String,
    command: IpcCommand,
}

#[derive(Debug, Serialize, Deserialize)]
struct IpcResponse {
    ok: bool,
    result: Option<Value>,
    error: Option<String>,
}

/// Running local IPC control server guard (removes `control.json` cleanly on shutdown).
#[derive(Debug)]
pub struct IpcServerGuard {
    pub info: ControlEndpointInfo,
    control_path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl IpcServerGuard {
    pub fn shutdown(self) {
        drop(self);
    }
}

impl Drop for IpcServerGuard {
    fn drop(&mut self) {
        self.task.abort();
        cleanup_control_file(&self.control_path, self.info.pid);
    }
}

/// Returns the default local control endpoint metadata path (`~/.unbezel/control.json`).
pub fn default_control_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(std::env::temp_dir, PathBuf::from);
    home.join(".unbezel").join("control.json")
}

/// Starts the loopback JSON-RPC control server and writes `~/.unbezel/control.json`.
pub async fn start_ipc_server(
    state: Arc<DaemonControlState>,
    port: u16,
    control_path: PathBuf,
) -> Result<IpcServerGuard, String> {
    let bind_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("bind local IPC {bind_addr} failed: {e}"))?;
    let bound_port = listener
        .local_addr()
        .map_err(|e| format!("query IPC local_addr failed: {e}"))?
        .port();
    let token = generate_session_token();
    let local_id = state.local_device.read().await.id.as_str().to_owned();
    let info = ControlEndpointInfo {
        host: Ipv4Addr::LOCALHOST.to_string(),
        port: bound_port,
        token: token.clone(),
        pid: std::process::id(),
        local_id,
        allow_agent: state.allow_agent.load(Ordering::Relaxed),
    };

    write_control_file(&control_path, &info)?;

    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let st = Arc::clone(&state);
            let tok = token.clone();
            tokio::spawn(async move {
                handle_ipc_connection(stream, st, &tok).await;
            });
        }
    });

    Ok(IpcServerGuard {
        info,
        control_path,
        task,
    })
}

/// Sends a single command to the currently running local `unbezel` daemon or GUI app.
pub async fn call_daemon(command: IpcCommand, control_path: Option<&Path>) -> Result<Value, String> {
    let path = control_path.map_or_else(default_control_path, Path::to_path_buf);
    let raw = tokio::fs::read_to_string(&path).await.map_err(|e| {
        format!(
            "cannot read daemon control file `{}` ({e}); start Unbezel app or `unbezel-cli run --allow-agent` first",
            path.display()
        )
    })?;
    let info: ControlEndpointInfo =
        serde_json::from_str(&raw).map_err(|e| format!("invalid control file JSON: {e}"))?;

    let addr = format!("{}:{}", info.host, info.port);
    let mut stream = TcpStream::connect(&addr).await.map_err(|e| {
        format!("cannot connect to unbezel daemon at {addr} ({e}); is Unbezel still running?")
    })?;

    let req = IpcRequest {
        token: info.token,
        command,
    };
    let mut line = serde_json::to_string(&req).map_err(|e| e.to_string())?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .await
        .map_err(|e| format!("write IPC request failed: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("flush IPC request failed: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader
        .read_line(&mut resp_line)
        .await
        .map_err(|e| format!("read IPC response failed: {e}"))?;
    if resp_line.trim().is_empty() {
        return Err("daemon closed IPC connection without response".to_owned());
    }
    let resp: IpcResponse =
        serde_json::from_str(&resp_line).map_err(|e| format!("invalid IPC response JSON: {e}"))?;
    if resp.ok {
        Ok(resp.result.unwrap_or(Value::Null))
    } else {
        Err(resp.error.unwrap_or_else(|| "unknown daemon error".to_owned()))
    }
}

async fn handle_ipc_connection(
    stream: TcpStream,
    state: Arc<DaemonControlState>,
    expected_token: &str,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    if reader.read_line(&mut line).await.is_err() || line.trim().is_empty() {
        return;
    }

    let response = match serde_json::from_str::<IpcRequest>(&line) {
        Ok(req) if req.token == expected_token => match dispatch_ipc(&state, req.command).await {
            Ok(result) => IpcResponse {
                ok: true,
                result: Some(result),
                error: None,
            },
            Err(error) => IpcResponse {
                ok: false,
                result: None,
                error: Some(error),
            },
        },
        Ok(_) => IpcResponse {
            ok: false,
            result: None,
            error: Some("unauthorized IPC token".to_owned()),
        },
        Err(e) => IpcResponse {
            ok: false,
            result: None,
            error: Some(format!("malformed IPC request: {e}")),
        },
    };

    if let Ok(mut out) = serde_json::to_string(&response) {
        out.push('\n');
        let _ = write_half.write_all(out.as_bytes()).await;
        let _ = write_half.flush().await;
    }
}

#[derive(Debug, Clone)]
enum ResolvedTarget {
    Local,
    HubRemote(DeskHubClient, DeviceId),
    LegacyRemote(LiveControlClient),
}

async fn resolve_target(
    state: &DaemonControlState,
    target: &str,
) -> Result<(ResolvedTarget, Option<DeskHubClient>, Option<LiveControlClient>), String> {
    let hub_opt = state.active_hub.read().await.clone();
    let peer_opt = state.active_peer.read().await.clone();
    let local_id = state.local_device.read().await.id.as_str().to_owned();
    let t = target.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("local") || t == local_id {
        return Ok((ResolvedTarget::Local, hub_opt, peer_opt));
    }

    if let Some(hub) = hub_opt.clone() {
        let peers = hub.list_peers().await.unwrap_or_default();
        if t.eq_ignore_ascii_case("peer") || t.eq_ignore_ascii_case("remote") {
            if let Some(first) = peers.first() {
                return Ok((
                    ResolvedTarget::HubRemote(hub, first.device.id.clone()),
                    hub_opt,
                    peer_opt,
                ));
            }
            return Err("no remote peer is currently connected".to_owned());
        }
        if let Some(found) = peers.iter().find(|p| p.device.id.as_str() == t) {
            return Ok((
                ResolvedTarget::HubRemote(hub, found.device.id.clone()),
                hub_opt,
                peer_opt,
            ));
        }
        let ids: Vec<&str> = peers.iter().map(|p| p.device.id.as_str()).collect();
        let connected = if ids.is_empty() {
            "none".to_owned()
        } else {
            ids.join(", ")
        };
        return Err(format!(
            "unknown target `{target}` (local=`{local_id}`, connected peers=[{connected}])"
        ));
    }

    if t.eq_ignore_ascii_case("peer") || t.eq_ignore_ascii_case("remote") {
        if let Some(peer) = peer_opt.clone() {
            return Ok((ResolvedTarget::LegacyRemote(peer), None, peer_opt));
        }
        return Err("no remote peer is currently connected".to_owned());
    }
    if let Some(ref peer) = peer_opt
        && t == peer.remote_device().id.as_str()
    {
        return Ok((ResolvedTarget::LegacyRemote(peer.clone()), None, peer_opt));
    }
    let connected = peer_opt
        .as_ref()
        .map_or_else(|| "none".to_owned(), |p| p.remote_device().id.to_string());
    Err(format!(
        "unknown target `{target}` (local=`{local_id}`, connected peer=`{connected}`)"
    ))
}

#[allow(clippy::too_many_lines)]
async fn dispatch_ipc(state: &DaemonControlState, cmd: IpcCommand) -> Result<Value, String> {
    match cmd {
        IpcCommand::Peers => {
            let local_dev = state.local_device.read().await.clone();
            if let Some(hub) = state.active_hub.read().await.clone() {
                let peers = hub.list_peers().await.unwrap_or_default();
                let first_dev = peers.first().map(|p| p.device.clone());
                return Ok(json!({
                    "local": local_dev,
                    "peer": first_dev,
                    "peers": peers,
                    "connected": !peers.is_empty(),
                    "allow_agent": state.allow_agent.load(Ordering::Relaxed),
                }));
            }
            let peer_opt = state.active_peer.read().await.clone();
            Ok(json!({
                "local": local_dev,
                "peer": peer_opt.as_ref().map(LiveControlClient::remote_device),
                "peers": peer_opt
                    .as_ref()
                    .map_or_default(|p| vec![json!({ "device": p.remote_device(), "connected": true })]),
                "connected": peer_opt.is_some(),
                "allow_agent": state.allow_agent.load(Ordering::Relaxed),
            }))
        }
        IpcCommand::State { target } => {
            let (which, hub_opt, peer_opt) = resolve_target(state, &target).await?;
            let snap = match which {
                ResolvedTarget::Local => {
                    if let Some(hub) = hub_opt {
                        hub.local_state().await?
                    } else if let Some(peer) = peer_opt {
                        peer.local_state().await?
                    } else {
                        build_idle_local_state(state).await
                    }
                }
                ResolvedTarget::HubRemote(hub, id) => hub.remote_state(id).await?,
                ResolvedTarget::LegacyRemote(peer) => peer.remote_state().await?,
            };
            serde_json::to_value(snap).map_err(|e| e.to_string())
        }
        IpcCommand::Screenshot {
            target,
            region,
            max_width,
        } => {
            let (which, hub_opt, peer_opt) = resolve_target(state, &target).await?;
            let req = ScreenCaptureRequest {
                request_id: 0,
                region,
                max_width,
                format: ImageFormat::Png,
            };
            let captured = match which {
                ResolvedTarget::Local => {
                    if let Some(hub) = hub_opt {
                        hub.capture_local_screen(req).await?
                    } else if let Some(peer) = peer_opt {
                        peer.capture_local_screen(req).await?
                    } else {
                        let services = state
                            .services
                            .read()
                            .await
                            .clone()
                            .ok_or_else(|| "local platform services not initialized yet".to_owned())?;
                        let cap = Arc::clone(&services.screen_capture);
                        tokio::task::spawn_blocking(move || cap.capture_screen(&req))
                            .await
                            .map_err(|e| format!("capture task panicked: {e}"))?
                            .map_err(|e| e.to_string())?
                    }
                }
                ResolvedTarget::HubRemote(hub, id) => hub.capture_remote_screen(id, req).await?,
                ResolvedTarget::LegacyRemote(peer) => peer.capture_remote_screen(req).await?,
            };
            let b64 = BASE64.encode(&captured.bytes);
            Ok(json!({
                "width": captured.width,
                "height": captured.height,
                "logical_width": captured.logical_width,
                "logical_height": captured.logical_height,
                "scale_factor": captured.scale_factor,
                "mime_type": captured.mime_type,
                "bytes_len": captured.bytes.len(),
                "bytes_base64": b64,
            }))
        }
        IpcCommand::Action { target, action } => {
            let (which, hub_opt, peer_opt) = resolve_target(state, &target).await?;
            let resp = match which {
                ResolvedTarget::Local => {
                    if let Some(hub) = hub_opt {
                        hub.exec_local_action(action).await?
                    } else if let Some(peer) = peer_opt {
                        peer.exec_local_action(action).await?
                    } else {
                        let services = state
                            .services
                            .read()
                            .await
                            .clone()
                            .ok_or_else(|| "local platform services not initialized yet".to_owned())?;
                        execute_agent_action(
                            0,
                            action,
                            Arc::clone(&services.injector),
                            Arc::clone(&services.clipboard),
                        )
                        .await
                    }
                }
                ResolvedTarget::HubRemote(hub, id) => hub.exec_remote_action(id, action).await?,
                ResolvedTarget::LegacyRemote(peer) => peer.exec_remote_action(action).await?,
            };
            let text = resp
                .clipboard_bytes
                .as_deref()
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(ToOwned::to_owned);
            let b64 = resp.clipboard_bytes.as_deref().map(|b| BASE64.encode(b));
            Ok(json!({
                "ok": resp.ok,
                "error": resp.error,
                "clipboard_text": text,
                "clipboard_base64": b64,
            }))
        }
        IpcCommand::Focus { target } => {
            let (which, hub_opt, peer_opt) = resolve_target(state, &target).await?;
            match which {
                ResolvedTarget::Local => {
                    if let Some(hub) = hub_opt {
                        hub.send(HubCommand::FocusLocal)?;
                    } else if let Some(peer) = peer_opt {
                        peer.send(RuntimeCommand::FocusLocal)?;
                    } else {
                        return Err("no remote peer is currently connected".to_owned());
                    }
                }
                ResolvedTarget::HubRemote(hub, id) => {
                    hub.send(HubCommand::FocusDevice { target: id })?;
                }
                ResolvedTarget::LegacyRemote(peer) => {
                    peer.send(RuntimeCommand::FocusPeer)?;
                }
            }
            Ok(json!({ "ok": true, "target": target }))
        }
        IpcCommand::Escape => {
            if let Some(hub) = state.active_hub.read().await.clone() {
                hub.send(HubCommand::EmergencyEscape)?;
            } else if let Some(peer) = state.active_peer.read().await.clone() {
                peer.send(RuntimeCommand::EmergencyEscape)?;
            } else if let Some(services) = state.services.read().await.clone() {
                let _ = services.injector.release_all();
                let _ = services.capture.set_capture_locked(false);
            }
            Ok(json!({ "ok": true }))
        }
        IpcCommand::PasteClipboard { mime_type } => {
            if let Some(hub) = state.active_hub.read().await.clone() {
                hub.send(HubCommand::RequestRemoteClipboardPaste { mime_type })?;
                return Ok(json!({ "ok": true }));
            }
            let peer = state
                .active_peer
                .read()
                .await
                .clone()
                .ok_or_else(|| "no remote peer is currently connected".to_owned())?;
            peer.send(RuntimeCommand::RequestRemoteClipboardPaste { mime_type })?;
            Ok(json!({ "ok": true }))
        }
        app_cmd @ (IpcCommand::Status
        | IpcCommand::Discovered
        | IpcCommand::StartListen { .. }
        | IpcCommand::Connect { .. }
        | IpcCommand::Disconnect { .. }
        | IpcCommand::SetLayout { .. }) => {
            let app_tx = state
                .app_ipc
                .read()
                .await
                .clone()
                .ok_or_else(|| "command requires running Unbezel desktop app".to_owned())?;
            let (tx, rx) = oneshot::channel();
            app_tx
                .send(AppIpcRequest {
                    command: app_cmd,
                    reply: tx,
                })
                .map_err(|_| "Unbezel app IPC backend closed".to_owned())?;
            tokio::time::timeout(std::time::Duration::from_secs(10), rx)
                .await
                .map_err(|_| "Unbezel app IPC command timed out after 10s".to_owned())?
                .map_err(|_| "Unbezel app IPC backend dropped reply".to_owned())?
        }
    }
}

async fn build_idle_local_state(state: &DaemonControlState) -> AgentStateSnapshot {
    let local_device = state.local_device.read().await.clone();
    let (cursor_x_px, cursor_y_px, held_keys, held_buttons) =
        if let Some(services) = state.services.read().await.clone() {
            let (x, y) = services.injector.cursor_position();
            (x, y, services.injector.held_keys(), services.injector.held_buttons())
        } else {
            (0.0, 0.0, Vec::new(), Vec::new())
        };
    AgentStateSnapshot {
        focus: FocusState::initial(local_device.id.clone()),
        device: local_device,
        cursor_x_px,
        cursor_y_px,
        held_keys,
        held_buttons,
        agent_enabled: state.allow_agent.load(Ordering::Relaxed),
        last_clipboard_offer: None,
        shelf_count: 0,
    }
}

fn generate_session_token() -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&std::process::id().to_le_bytes());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    hasher.update(&nanos.to_le_bytes());
    let rs = RandomState::new();
    let mut h1 = rs.build_hasher();
    h1.write_u64(0x9E37_79B9_7F4A_7C15);
    hasher.update(&h1.finish().to_le_bytes());
    let rs2 = RandomState::new();
    let mut h2 = rs2.build_hasher();
    h2.write_u128(nanos);
    hasher.update(&h2.finish().to_le_bytes());
    hasher.finalize().to_hex()[..32].to_owned()
}

fn write_control_file(path: &Path, info: &ControlEndpointInfo) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create control dir `{}` failed: {e}", parent.display()))?;
    }
    let json_bytes = serde_json::to_vec_pretty(info).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json_bytes)
        .map_err(|e| format!("write `{}` failed: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("rename control file failed: {e}"))?;
    Ok(())
}

fn cleanup_control_file(path: &Path, pid: u32) {
    if let Ok(raw) = std::fs::read_to_string(path)
        && let Ok(info) = serde_json::from_str::<ControlEndpointInfo>(&raw)
        && info.pid == pid
    {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_platform::MockPlatform;
    use unbezel_proto::{
        AgentKeyboardAction, AgentPointerAction, DeviceCapabilities, DeviceId, DeviceRole,
        DisplaySpec, MouseButton, Platform,
    };

    use crate::split_platform_bundle;

    #[tokio::test]
    async fn ipc_loopback_server_handles_state_screenshot_and_actions() {
        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).expect("split");
        let local_device = DeviceInfo::new(
            DeviceId::new("mac-test"),
            "Mac Test",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1728, 1117, 14.2, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let state = Arc::new(DaemonControlState::new(
            local_device,
            true,
            Some(services),
        ));
        let ctl_path = std::env::temp_dir().join(format!(
            "unbezel-runtime-ipc-test-{}.json",
            std::process::id()
        ));
        let guard = start_ipc_server(state, 0, ctl_path.clone())
            .await
            .expect("start ipc");

        let peers = call_daemon(IpcCommand::Peers, Some(&ctl_path))
            .await
            .expect("peers");
        assert_eq!(peers["local"]["id"], "mac-test");
        assert_eq!(peers["connected"], false);

        let shot = call_daemon(
            IpcCommand::Screenshot {
                target: "local".to_owned(),
                region: Some(ScreenRegion {
                    x: 0,
                    y: 0,
                    width: 200,
                    height: 100,
                }),
                max_width: Some(100),
            },
            Some(&ctl_path),
        )
        .await
        .expect("screenshot");
        assert_eq!(shot["width"], 100);
        assert_eq!(shot["height"], 50);

        let click = call_daemon(
            IpcCommand::Action {
                target: "local".to_owned(),
                action: AgentAction::Pointer(AgentPointerAction::Click {
                    x_px: 123.0,
                    y_px: 456.0,
                    button: MouseButton::Left,
                    count: 1,
                }),
            },
            Some(&ctl_path),
        )
        .await
        .expect("click");
        assert_eq!(click["ok"], true);

        let typed = call_daemon(
            IpcCommand::Action {
                target: "local".to_owned(),
                action: AgentAction::Keyboard(AgentKeyboardAction::TypeText {
                    text: "hello".to_owned(),
                }),
            },
            Some(&ctl_path),
        )
        .await
        .expect("type");
        assert_eq!(typed["ok"], true);

        let st = call_daemon(
            IpcCommand::State {
                target: "local".to_owned(),
            },
            Some(&ctl_path),
        )
        .await
        .expect("state");
        assert_eq!(st["cursor_x_px"], 123.0);
        assert_eq!(st["cursor_y_px"], 456.0);

        guard.shutdown();
        assert!(!ctl_path.exists());
    }
}
