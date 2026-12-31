//! Shared local loopback JSON-RPC IPC server and client for controlling a running `unbezel` daemon
//! (the desktop GUI).
//!
//! Uses `127.0.0.1:<port>` with a per-session random bearer token persisted to
//! `~/.unbezel/control.json`, working identically across macOS, Windows, and Linux.

mod jobs;
pub use jobs::TaskOperation;

use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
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
    AgentAction, AgentStateSnapshot, CallerIdentity, CapabilityKind, CapabilityStatus,
    CommandOutcome, DenialReason, DeviceCapabilityReport, DeviceId, DeviceInfo, DeviceNotification,
    FocusState, ImageFormat, MAX_NOTIFICATION_APP_ID_BYTES, NotificationKind, OverwritePolicy,
    PermissionPolicy, Platform, RemoteCommandRequest, ScreenCaptureRequest, ScreenRegion,
    UiTreeRequest, truncate_utf8_bytes,
};
use unbezel_transport::storage::{data_dir, write_atomic};

use crate::{
    agent_exec::execute_agent_action,
    audit::AuditAndCallerState,
    hub::{DeskHubClient, HubCommand},
    log_store::UnbezelLogStore,
    session::{LiveControlClient, PlatformServices, RuntimeCommand},
    shell::{
        build_local_capability_report, current_execution_account, execute_local_command,
    },
    ssh::{list_ssh_hosts, run_ssh_command, ssh_pull_file, ssh_push_file, strip_ssh_prefix},
    telemetry::DiagnosticsSnapshot,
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
    pub permission_policy: RwLock<PermissionPolicy>,
    pub local_fingerprint: RwLock<String>,
    pub inbox_dir: RwLock<PathBuf>,
    pub audit: AuditAndCallerState,
    jobs: crate::tasks::Registry,
    vault: Arc<crate::tasks::Vault>,
    pub log_store: RwLock<Arc<UnbezelLogStore>>,
    pub services: RwLock<Option<PlatformServices>>,
    pub active_peer: RwLock<Option<LiveControlClient>>,
    pub active_hub: RwLock<Option<DeskHubClient>>,
    pub personal: RwLock<Option<crate::personal::PersonalSpace>>,
    pub app_ipc: RwLock<Option<mpsc::UnboundedSender<AppIpcRequest>>>,
}

impl DaemonControlState {
    pub async fn set_policy(&self, policy: PermissionPolicy) {
        let mut current = self.permission_policy.write().await;
        if !policy.command_exec {
            self.jobs.revoke(None, None);
        }
        *current = policy;
    }

    pub fn revoke_caller(&self, id: &str) {
        self.audit.revoke_caller(id);
        for kind in ["Cli", "McpClient"] {
            let owner = format!("{kind}:{id}");
            self.vault.revoke(&owner);
            self.jobs.revoke(None, Some(&owner));
        }
    }

    pub fn new(
        local_device: DeviceInfo,
        allow_agent: bool,
        services: Option<PlatformServices>,
    ) -> Self {
        Self {
            local_device: RwLock::new(local_device),
            allow_agent: AtomicBool::new(allow_agent),
            permission_policy: RwLock::new(PermissionPolicy::from_allow_agent(allow_agent)),
            local_fingerprint: RwLock::new(String::new()),
            inbox_dir: RwLock::new(std::env::temp_dir().join("unbezel-shelf-inbox")),
            audit: AuditAndCallerState::new(),
            jobs: crate::tasks::Registry::default(),
            vault: Arc::default(),
            log_store: RwLock::new(Arc::new(UnbezelLogStore::in_memory_only())),
            services: RwLock::new(services),
            active_peer: RwLock::new(None),
            active_hub: RwLock::new(None),
            personal: RwLock::new(None),
            app_ipc: RwLock::new(None),
        }
    }
}

/// Incoming local IPC command payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcCommand {
    Peers,
    PeerSummary,
    Task {
        target: String,
        operation: TaskOperation,
    },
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
    UiTree {
        target: String,
        max_depth: Option<u16>,
        #[serde(default)]
        include_invisible: bool,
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
    Disconnect {
        device_id: String,
    },
    SetLayout {
        device_id: String,
        edge: Option<String>,
        origin_x_mm: Option<f32>,
        origin_y_mm: Option<f32>,
    },
    Capabilities {
        target: String,
    },
    SetPolicy {
        policy: PermissionPolicy,
    },
    ListCallers,
    RevokeCaller {
        caller_id: String,
    },
    RestoreCaller {
        caller_id: String,
    },
    ActivityLog {
        limit: Option<usize>,
    },
    SshHosts,
    ExecCommand {
        target: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        cwd: Option<String>,
        timeout_ms: Option<u64>,
        #[serde(default = "default_use_shell")]
        use_shell: bool,
    },
    FilePush {
        target: String,
        local_path: String,
        remote_path: String,
        #[serde(default)]
        overwrite: OverwritePolicy,
    },
    FilePull {
        target: String,
        remote_path: String,
        local_path: String,
        #[serde(default)]
        overwrite: OverwritePolicy,
    },
    Diagnostics,
    Logs {
        target: Option<String>,
        limit: Option<usize>,
        #[serde(default = "default_include_diagnostics")]
        include_diagnostics: bool,
    },
    TraceStart {
        duration_secs: Option<u64>,
    },
    TraceStop,
    TraceSnapshot,
    TraceMark {
        #[serde(default)]
        reason: Option<String>,
    },
    ExportDiagnostics {
        target: Option<String>,
        out_path: Option<String>,
        log_limit: Option<usize>,
    },
    SetWorkspaceMode {
        mode: String,
    },
    WakeDisplay {
        target: String,
        #[serde(default)]
        slide_in: bool,
    },
    StreamStart {
        target: String,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        max_width: Option<u32>,
        #[serde(default)]
        display_index: Option<u32>,
        #[serde(default)]
        audio: Option<bool>,
    },
    StreamStop {
        #[serde(default)]
        target: Option<String>,
    },
    StreamStats {
        #[serde(default)]
        target: Option<String>,
    },
    Notify {
        app_name: String,
        #[serde(default)]
        app_id: Option<String>,
        #[serde(default)]
        notification_id: Option<String>,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        unread_count: Option<u32>,
        #[serde(default)]
        kind: Option<NotificationKind>,
        #[serde(default)]
        target: Option<String>,
    },
}

static NEXT_IPC_NOTIFY_SEQ: AtomicU64 = AtomicU64::new(1);

fn derive_cli_app_id(app_name: &str) -> String {
    let mut slug = String::from("cli.");
    let mut prev_dash = true;
    for ch in app_name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && slug.len() > 4 {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.len() <= 4 {
        return "cli.task".to_owned();
    }
    truncate_utf8_bytes(&slug, MAX_NOTIFICATION_APP_ID_BYTES)
        .trim_end_matches('-')
        .to_owned()
}

const fn default_use_shell() -> bool {
    true
}

const fn default_include_diagnostics() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize)]
struct IpcRequest {
    token: String,
    #[serde(default)]
    caller: CallerIdentity,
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
    data_dir().join("control.json")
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

/// Sends a single command to the currently running local `unbezel` daemon or GUI app
/// using the default CLI caller identity.
pub async fn call_daemon(command: IpcCommand, control_path: Option<&Path>) -> Result<Value, String> {
    call_daemon_as(command, CallerIdentity::default(), control_path).await
}

/// Sends a single command to the currently running local `unbezel` daemon or GUI app
/// tagged with an explicit [`CallerIdentity`] (distinguishing Human UI, CLI, and specific MCP clients).
pub async fn call_daemon_as(
    command: IpcCommand,
    caller: CallerIdentity,
    control_path: Option<&Path>,
) -> Result<Value, String> {
    let path = control_path.map_or_else(default_control_path, Path::to_path_buf);
    let raw = tokio::fs::read_to_string(&path).await.map_err(|e| {
        format!(
            "cannot read daemon control file `{}` ({e}); start Unbezel app first",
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
        caller,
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
        Ok(req) if req.token == expected_token => {
            if let Err((reason, msg)) = state.audit.check_and_touch(&req.caller) {
                state.audit.record_activity(
                    &req.caller,
                    "local",
                    command_op_name(&req.command),
                    None,
                    "ipc",
                    false,
                    Some(reason),
                    "caller revoked",
                );
                IpcResponse {
                    ok: false,
                    result: None,
                    error: Some(format!("{}: {msg}", reason.as_code())),
                }
            } else {
                match dispatch_ipc(&state, &req.caller, req.command).await {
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
                }
            }
        }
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

fn command_op_name(cmd: &IpcCommand) -> &'static str {
    match cmd {
        IpcCommand::Peers | IpcCommand::PeerSummary => "peers",
        IpcCommand::Task { operation, .. } => operation.name(),
        IpcCommand::State { .. } => "state",
        IpcCommand::Screenshot { .. } => "screenshot",
        IpcCommand::Action { .. } => "action",
        IpcCommand::UiTree { .. } => "ui_tree",
        IpcCommand::Focus { .. } => "focus",
        IpcCommand::Escape => "escape",
        IpcCommand::PasteClipboard { .. } => "paste_clipboard",
        IpcCommand::Status => "status",
        IpcCommand::Discovered => "discovered",
        IpcCommand::StartListen { .. } => "start_listen",
        IpcCommand::Disconnect { .. } => "disconnect",
        IpcCommand::SetLayout { .. } => "set_layout",
        IpcCommand::Capabilities { .. } => "capabilities",
        IpcCommand::SetPolicy { .. } => "set_policy",
        IpcCommand::ListCallers => "list_callers",
        IpcCommand::RevokeCaller { .. } => "revoke_caller",
        IpcCommand::RestoreCaller { .. } => "restore_caller",
        IpcCommand::ActivityLog { .. } => "activity_log",
        IpcCommand::SshHosts => "ssh_hosts",
        IpcCommand::ExecCommand { .. } => "exec_command",
        IpcCommand::FilePush { .. } => "file_push",
        IpcCommand::FilePull { .. } => "file_pull",
        IpcCommand::Diagnostics => "diagnostics",
        IpcCommand::Logs { .. } => "logs",
        IpcCommand::TraceStart { .. } => "trace_start",
        IpcCommand::TraceStop => "trace_stop",
        IpcCommand::TraceSnapshot => "trace_snapshot",
        IpcCommand::TraceMark { .. } => "trace_mark",
        IpcCommand::ExportDiagnostics { .. } => "export_diagnostics",
        IpcCommand::SetWorkspaceMode { .. } => "set_workspace_mode",
        IpcCommand::WakeDisplay { .. } => "wake_display",
        IpcCommand::StreamStart { .. } => "stream_start",
        IpcCommand::StreamStop { .. } => "stream_stop",
        IpcCommand::StreamStats { .. } => "stream_stats",
        IpcCommand::Notify { .. } => "notify",
    }
}

#[derive(Debug, Clone)]
enum ResolvedTarget {
    Local,
    HubRemote(DeskHubClient, DeviceId),
    LegacyRemote(LiveControlClient),
    Ssh(String),
}

async fn resolve_target(
    state: &DaemonControlState,
    target: &str,
    allow_ssh: bool,
) -> Result<(ResolvedTarget, Option<DeskHubClient>, Option<LiveControlClient>), String> {
    let hub_opt = state.active_hub.read().await.clone();
    let peer_opt = state.active_peer.read().await.clone();
    let local_id = state.local_device.read().await.id.as_str().to_owned();
    let t = target.trim();
    if t.starts_with("fp:") && hub_opt.is_none() {
        return Err("device_offline: fingerprint not connected".into());
    }
    if t.is_empty() || t.eq_ignore_ascii_case("local") || (t == local_id && !t.starts_with("fp:")) {
        return Ok((ResolvedTarget::Local, hub_opt, peer_opt));
    }

    if allow_ssh
        && let Some(ssh_host) = strip_ssh_prefix(t)
        && !ssh_host.is_empty()
    {
        return Ok((ResolvedTarget::Ssh(ssh_host.to_owned()), hub_opt, peer_opt));
    }

    if let Some(hub) = hub_opt.clone() {
        let peers: Vec<_> = hub
            .list_peers()
            .await?
            .into_iter()
            .filter(|p| p.connected)
            .collect();
        let found = if let Some(fp) = t.strip_prefix("fp:") {
            let mut matches = peers.iter().filter(|p| !fp.is_empty() && p.fingerprint == fp);
            let found = matches.next().ok_or("device_offline: fingerprint not connected")?;
            if matches.next().is_some() {
                return Err("target_ambiguous: duplicate fingerprint".to_owned());
            }
            Some(found)
        } else if t.eq_ignore_ascii_case("peer") || t.eq_ignore_ascii_case("remote") {
            match peers.as_slice() {
                [only] => Some(only),
                [] => return Err("device_offline: no remote peer is currently connected".into()),
                _ => {
                    let ids: Vec<&str> = peers.iter().map(|p| p.device.id.as_str()).collect();
                    return Err(format!(
                        "target_ambiguous: ambiguous target `{target}` with {} peers connected [{}]; pass an explicit device_id",
                        peers.len(), ids.join(", ")
                    ));
                }
            }
        } else {
            peers.iter().find(|p| p.device.id.as_str() == t)
        };
        if let Some(peer) = found {
            let id = peer.device.id.clone();
            let client = hub.for_connection(id.clone(), peer.generation);
            return Ok((ResolvedTarget::HubRemote(client, id), hub_opt, peer_opt));
        }
        if allow_ssh && list_ssh_hosts().iter().any(|h| h.alias == t) {
            return Ok((ResolvedTarget::Ssh(t.to_owned()), hub_opt, peer_opt));
        }
        let ids: Vec<&str> = peers.iter().map(|p| p.device.id.as_str()).collect();
        let connected = if ids.is_empty() {
            "none".to_owned()
        } else {
            ids.join(", ")
        };
        return Err(format!(
            "{}: unknown target `{target}` (local=`{local_id}`, connected peers=[{connected}])",
            DenialReason::DeviceOffline.as_code()
        ));
    }

    if t.eq_ignore_ascii_case("peer") || t.eq_ignore_ascii_case("remote") {
        if let Some(peer) = peer_opt.clone() {
            return Ok((ResolvedTarget::LegacyRemote(peer), None, peer_opt));
        }
        return Err(format!(
            "{}: no remote peer is currently connected",
            DenialReason::DeviceOffline.as_code()
        ));
    }
    if let Some(ref peer) = peer_opt
        && t == peer.remote_device().id.as_str()
    {
        return Ok((ResolvedTarget::LegacyRemote(peer.clone()), None, peer_opt));
    }
    if allow_ssh && list_ssh_hosts().iter().any(|h| h.alias == t) {
        return Ok((ResolvedTarget::Ssh(t.to_owned()), None, peer_opt));
    }
    let connected = peer_opt
        .as_ref()
        .map_or_else(|| "none".to_owned(), |p| p.remote_device().id.to_string());
    Err(format!(
        "{}: unknown target `{target}` (local=`{local_id}`, connected peer=`{connected}`)",
        DenialReason::DeviceOffline.as_code()
    ))
}

#[allow(clippy::too_many_lines)]
async fn dispatch_ipc(
    state: &DaemonControlState,
    caller: &CallerIdentity,
    cmd: IpcCommand,
) -> Result<Value, String> {
    match cmd {
        IpcCommand::PeerSummary => jobs::summary(state).await,
        IpcCommand::Task { target, operation } => {
            jobs::dispatch(state, caller, &target, operation).await
        }
        IpcCommand::Peers => {
            let updates = if let Some(app) = state.app_ipc.read().await.clone() {
                let (reply, rx) = oneshot::channel();
                let _ = app.send(AppIpcRequest {
                    command: IpcCommand::Peers,
                    reply,
                });
                tokio::time::timeout(std::time::Duration::from_secs(2), rx)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .and_then(Result::ok)
            } else {
                None
            };
            let space = state.personal.read().await.clone();
            let personal_devices = space
                .as_ref()
                .map_or_default(crate::personal::PersonalSpace::devices);
            let local_dev = state.local_device.read().await.clone();
            let local_fp = state.local_fingerprint.read().await.clone();
            let ssh_hosts = list_ssh_hosts();
            if let Some(hub) = state.active_hub.read().await.clone() {
                let all_peers = hub.list_peers().await.unwrap_or_default();
                let peers: Vec<_> = all_peers.iter().filter(|p| p.connected).cloned().collect();
                let reachable_peers: Vec<_> = all_peers
                    .iter()
                    .filter(|p| !p.connected && p.reachable)
                    .cloned()
                    .collect();
                let workspace_mode = hub.snapshot().await.ok().map(|s| match s.workspace_mode {
                    unbezel_core::WorkspaceMode::Desk => "desk",
                    unbezel_core::WorkspaceMode::Portable => "portable",
                });
                let first_dev = peers.first().map(|p| p.device.clone());
                let any_connected = !peers.is_empty();
                return Ok(json!({
                    "personal_devices": personal_devices, "updates": updates,
                    "local": local_dev,
                    "local_fingerprint": local_fp,
                    "peer": first_dev,
                    "peers": peers,
                    "reachable_peers": reachable_peers,
                    "workspace_mode": workspace_mode,
                    "ssh_hosts": ssh_hosts,
                    "connected": any_connected,
                    "allow_agent": state.allow_agent.load(Ordering::Relaxed),
                }));
            }
            let peer_opt = state.active_peer.read().await.clone();
            Ok(json!({
                "personal_devices": personal_devices, "updates": updates,
                "local": local_dev,
                "local_fingerprint": local_fp,
                "peer": peer_opt.as_ref().map(LiveControlClient::remote_device),
                "peers": peer_opt
                    .as_ref()
                    .map_or_default(|p| vec![json!({ "device": p.remote_device(), "connected": true })]),
                "ssh_hosts": ssh_hosts,
                "connected": peer_opt.is_some(),
                "allow_agent": state.allow_agent.load(Ordering::Relaxed),
            }))
        }
        IpcCommand::State { target } => {
            let (which, hub_opt, peer_opt) = resolve_target(state, &target, false).await?;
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
                ResolvedTarget::Ssh(host) => {
                    return Err(format!(
                        "{}: SSH-only host `{host}` does not expose desktop state",
                        DenialReason::PlatformUnsupported.as_code()
                    ));
                }
            };
            serde_json::to_value(snap).map_err(|e| e.to_string())
        }
        IpcCommand::Screenshot {
            target,
            region,
            max_width,
        } => {
            let (which, hub_opt, peer_opt) = resolve_target(state, &target, false).await?;
            let req = ScreenCaptureRequest {
                request_id: 0,
                region,
                max_width,
                format: ImageFormat::Png,
            };
            let (transport, target_label, captured) = match which {
                ResolvedTarget::Local => {
                    let cap = if let Some(hub) = hub_opt {
                        hub.capture_local_screen(req).await
                    } else if let Some(peer) = peer_opt {
                        peer.capture_local_screen(req).await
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
                            .map_err(|e| format!("capture task panicked: {e}"))
                            .and_then(|r| r.map_err(|e| e.to_string()))
                    };
                    ("local", "local".to_owned(), cap)
                }
                ResolvedTarget::HubRemote(hub, id) => {
                    let lbl = id.to_string();
                    ("quic", lbl, hub.capture_remote_screen(id, req).await)
                }
                ResolvedTarget::LegacyRemote(peer) => {
                    let lbl = peer.remote_device().id.to_string();
                    ("quic", lbl, peer.capture_remote_screen(req).await)
                }
                ResolvedTarget::Ssh(host) => {
                    return Err(format!(
                        "{}: SSH-only host `{host}` does not support screenshot",
                        DenialReason::PlatformUnsupported.as_code()
                    ));
                }
            };
            let captured = match captured {
                Ok(c) => {
                    state.audit.record_activity(
                        caller,
                        &target_label,
                        "screenshot",
                        None,
                        transport,
                        true,
                        None,
                        format!("{}x{} PNG ({} B)", c.width, c.height, c.bytes.len()),
                    );
                    c
                }
                Err(e) => {
                    state.audit.record_activity(
                        caller,
                        &target_label,
                        "screenshot",
                        None,
                        transport,
                        false,
                        infer_denial_reason(&e),
                        "screenshot denied or failed",
                    );
                    return Err(e);
                }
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
            let (which, hub_opt, peer_opt) = resolve_target(state, &target, false).await?;
            let op_label = match &action {
                AgentAction::Pointer(_) => "pointer",
                AgentAction::Keyboard(_) => "keyboard",
                AgentAction::ClipboardRead { .. } => "clipboard_read",
                AgentAction::ClipboardWrite { .. } => "clipboard_write",
                AgentAction::UiAction(_) => "ui_action",
            };
            let (transport, target_label, resp) = match which {
                ResolvedTarget::Local => {
                    let r = if let Some(hub) = hub_opt {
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
                    };
                    ("local", "local".to_owned(), r)
                }
                ResolvedTarget::HubRemote(hub, id) => {
                    let lbl = id.to_string();
                    ("quic", lbl, hub.exec_remote_action(id, action).await?)
                }
                ResolvedTarget::LegacyRemote(peer) => {
                    let lbl = peer.remote_device().id.to_string();
                    ("quic", lbl, peer.exec_remote_action(action).await?)
                }
                ResolvedTarget::Ssh(host) => {
                    return Err(format!(
                        "{}: SSH-only host `{host}` does not support GUI input actions",
                        DenialReason::PlatformUnsupported.as_code()
                    ));
                }
            };
            state.audit.record_activity(
                caller,
                target_label,
                op_label,
                None,
                transport,
                resp.ok,
                resp.error.as_deref().and_then(infer_denial_reason),
                if resp.ok { "ok" } else { "denied or failed" },
            );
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
        IpcCommand::UiTree {
            target,
            max_depth,
            include_invisible,
        } => {
            let (which, hub_opt, _peer_opt) = resolve_target(state, &target, false).await?;
            let req = UiTreeRequest {
                request_id: 0,
                max_depth,
                include_invisible,
            };
            let (transport, target_label, resp) = match which {
                ResolvedTarget::Local => {
                    let r = if let Some(hub) = hub_opt {
                        hub.dump_local_ui_tree(req).await?
                    } else {
                        let services = state
                            .services
                            .read()
                            .await
                            .clone()
                            .ok_or_else(|| {
                                "local platform services not initialized yet".to_owned()
                            })?;
                        let injector = Arc::clone(&services.injector);
                        tokio::task::spawn_blocking(move || injector.dump_ui_tree(&req))
                            .await
                            .map_err(|e| format!("ui tree task panicked: {e}"))?
                            .map_err(|e| e.to_string())?
                    };
                    ("local", "local".to_owned(), r)
                }
                ResolvedTarget::HubRemote(hub, id) => {
                    let lbl = id.to_string();
                    ("quic", lbl, hub.dump_remote_ui_tree(id, req).await?)
                }
                ResolvedTarget::LegacyRemote(_) => {
                    return Err(format!(
                        "{}: legacy single-peer session does not support UI tree inspection",
                        DenialReason::PlatformUnsupported.as_code()
                    ));
                }
                ResolvedTarget::Ssh(host) => {
                    return Err(format!(
                        "{}: SSH-only host `{host}` does not support UI tree inspection",
                        DenialReason::PlatformUnsupported.as_code()
                    ));
                }
            };
            state.audit.record_activity(
                caller,
                target_label,
                "ui_tree",
                None,
                transport,
                resp.ok,
                None,
                if resp.ok {
                    format!("nodes={}", resp.nodes.len())
                } else {
                    resp.error
                        .clone()
                        .unwrap_or_else(|| "ui_tree failed".to_owned())
                },
            );
            serde_json::to_value(resp).map_err(|e| e.to_string())
        }
        IpcCommand::Focus { target } => {
            let (which, hub_opt, peer_opt) = resolve_target(state, &target, false).await?;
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
                ResolvedTarget::Ssh(host) => {
                    return Err(format!(
                        "{}: SSH-only host `{host}` has no desktop focus",
                        DenialReason::PlatformUnsupported.as_code()
                    ));
                }
            }
            state.audit.record_activity(
                caller,
                &target,
                "focus",
                None,
                "quic",
                true,
                None,
                "focus switched",
            );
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
        IpcCommand::Capabilities { target } => {
            let (which, hub_opt, peer_opt) = resolve_target(state, &target, true).await?;
            let report = match which {
                ResolvedTarget::Local => {
                    if let Some(hub) = hub_opt {
                        hub.local_capabilities().await?
                    } else if let Some(peer) = peer_opt {
                        peer.local_capabilities().await?
                    } else {
                        let dev = state.local_device.read().await.clone();
                        let fp = state.local_fingerprint.read().await.clone();
                        let pol = state.permission_policy.read().await.clone();
                        let mut report = build_local_capability_report(&dev, &fp, &pol);
                        crate::shell::describe_file_scope(
                            &mut report,
                            &state.inbox_dir.read().await,
                        );
                        report
                    }
                }
                ResolvedTarget::HubRemote(hub, id) => hub.remote_capabilities(id).await?,
                ResolvedTarget::LegacyRemote(peer) => peer.remote_capabilities().await?,
                ResolvedTarget::Ssh(host) => build_ssh_capability_report(&host),
            };
            let mut value = serde_json::to_value(&report).map_err(|e| e.to_string())?;
            let roots: Vec<_> = report
                .policy
                .allowed_file_roots
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            for cap in &report.capabilities {
                let field = match cap.capability {
                    unbezel_proto::CapabilityKind::FileRead => "read",
                    unbezel_proto::CapabilityKind::FileWrite => "write",
                    _ => continue,
                };
                let scope = if !cap.available {
                    json!({"scope":"denied","roots":[]})
                } else if !roots.is_empty() {
                    json!({"scope":"restricted","roots":roots})
                } else if let Some(inbox) = cap
                    .detail
                    .as_deref()
                    .and_then(|d| d.strip_prefix("inbox_only:"))
                {
                    json!({"scope":"inbox_only","roots":[inbox]})
                } else {
                    json!({"scope":"unknown","roots":null})
                };
                value["file_access"][field] = scope;
            }
            value["daemon_version"] = json!(env!("CARGO_PKG_VERSION"));
            Ok(value)
        }
        IpcCommand::SetPolicy { policy } => {
            state.set_policy(policy.clone()).await;
            let any_agent = policy.screenshot
                || policy.input
                || policy.file_read
                || policy.file_write
                || policy.command_exec;
            state.allow_agent.store(any_agent, Ordering::Relaxed);
            if let Some(hub) = state.active_hub.read().await.clone() {
                let _ = hub.send(HubCommand::SetPermissionPolicy {
                    policy: policy.clone(),
                });
            }
            if let Some(peer) = state.active_peer.read().await.clone() {
                let _ = peer.send(RuntimeCommand::SetPermissionPolicy {
                    policy: policy.clone(),
                });
            }
            if let Some(app_tx) = state.app_ipc.read().await.clone() {
                let (tx, rx) = oneshot::channel();
                let _ = app_tx.send(AppIpcRequest {
                    command: IpcCommand::SetPolicy {
                        policy: policy.clone(),
                    },
                    reply: tx,
                });
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rx).await;
            }
            state.audit.record_activity(
                caller,
                "local",
                "set_policy",
                Some(current_execution_account()),
                "local",
                true,
                None,
                format!(
                    "screenshot={} input={} file_read={} file_write={} command_exec={}",
                    policy.screenshot,
                    policy.input,
                    policy.file_read,
                    policy.file_write,
                    policy.command_exec
                ),
            );
            serde_json::to_value(policy).map_err(|e| e.to_string())
        }
        IpcCommand::ListCallers => Ok(json!({
            "callers": state.audit.list_callers(),
        })),
        IpcCommand::RevokeCaller { caller_id } => {
            state.revoke_caller(&caller_id);
            if let Some(app_tx) = state.app_ipc.read().await.clone() {
                let (tx, rx) = oneshot::channel();
                let _ = app_tx.send(AppIpcRequest {
                    command: IpcCommand::RevokeCaller {
                        caller_id: caller_id.clone(),
                    },
                    reply: tx,
                });
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rx).await;
            }
            state.audit.record_activity(
                caller,
                "local",
                "revoke_caller",
                None,
                "local",
                true,
                None,
                format!("revoked caller `{caller_id}`"),
            );
            Ok(json!({ "ok": true, "caller_id": caller_id, "revoked": true }))
        }
        IpcCommand::RestoreCaller { caller_id } => {
            state.audit.restore_caller(&caller_id);
            if let Some(app_tx) = state.app_ipc.read().await.clone() {
                let (tx, rx) = oneshot::channel();
                let _ = app_tx.send(AppIpcRequest {
                    command: IpcCommand::RestoreCaller {
                        caller_id: caller_id.clone(),
                    },
                    reply: tx,
                });
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rx).await;
            }
            state.audit.record_activity(
                caller,
                "local",
                "restore_caller",
                None,
                "local",
                true,
                None,
                format!("restored caller `{caller_id}`"),
            );
            Ok(json!({ "ok": true, "caller_id": caller_id, "revoked": false }))
        }
        IpcCommand::ActivityLog { limit } => Ok(json!({
            "records": state.audit.recent_activity(limit.unwrap_or(100)),
        })),
        IpcCommand::SshHosts => Ok(json!({
            "hosts": list_ssh_hosts(),
        })),
        IpcCommand::ExecCommand {
            target,
            command,
            args,
            cwd,
            timeout_ms,
            use_shell,
        } => {
            let (which, _, _) = resolve_target(state, &target, true).await?;
            let req = RemoteCommandRequest {
                request_id: 0,
                command: command.clone(),
                args,
                cwd: cwd.clone(),
                timeout_ms: timeout_ms.unwrap_or(30_000),
                use_shell,
            };
            let result = match which {
                ResolvedTarget::Local => {
                    let pol = state.permission_policy.read().await.clone();
                    if pol.command_exec {
                        let (_tx, rx) = tokio::sync::watch::channel(false);
                        execute_local_command(
                            req,
                            state.local_device.read().await.id.to_string(),
                            "local".to_owned(),
                            rx,
                            Arc::new(|_, _| {}),
                        )
                        .await
                    } else {
                        unbezel_proto::RemoteCommandResult {
                            request_id: 0,
                            target_device: state.local_device.read().await.id.to_string(),
                            transport: "local".to_owned(),
                            execution_account: current_execution_account(),
                            outcome: CommandOutcome::Denied,
                            exit_code: None,
                            stdout: String::new(),
                            stderr: String::new(),
                            duration_ms: 0,
                            denial_reason: Some(DenialReason::UserDenied),
                            error: Some(
                                "local command_exec is disabled in permission policy".to_owned(),
                            ),
                        }
                    }
                }
                ResolvedTarget::HubRemote(hub, id) => hub.exec_remote_command(id, req).await?,
                ResolvedTarget::LegacyRemote(peer) => peer.exec_remote_command(req).await?,
                ResolvedTarget::Ssh(host) => {
                    run_ssh_command(0, &host, &command, cwd.as_deref(), req.timeout_ms, None).await
                }
            };
            // Privacy-safe audit: never record command body or stdout/stderr.
            state.audit.record_activity(
                caller,
                &result.target_device,
                "exec_command",
                Some(result.execution_account.clone()),
                &result.transport,
                result.outcome == CommandOutcome::Completed && result.exit_code == Some(0),
                result.denial_reason,
                format!(
                    "outcome={:?} exit_code={:?} duration_ms={}",
                    result.outcome, result.exit_code, result.duration_ms
                ),
            );
            Ok(crate::tasks::result_json(&result))
        }
        IpcCommand::FilePush {
            target,
            local_path,
            remote_path,
            overwrite,
        } => {
            let (which, _, _) = resolve_target(state, &target, true).await?;
            let src = PathBuf::from(&local_path);
            let (transport, target_label, resp) = match which {
                ResolvedTarget::Local => {
                    return Err(
                        "file_push requires a remote peer or SSH host target".to_owned(),
                    );
                }
                ResolvedTarget::HubRemote(hub, id) => {
                    let lbl = id.to_string();
                    (
                        "quic",
                        lbl,
                        hub.push_file(id, src, remote_path, overwrite).await?,
                    )
                }
                ResolvedTarget::LegacyRemote(peer) => {
                    let lbl = peer.remote_device().id.to_string();
                    (
                        "quic",
                        lbl,
                        peer.push_file(src, remote_path, overwrite).await?,
                    )
                }
                ResolvedTarget::Ssh(host) => (
                    "ssh",
                    format!("ssh:{host}"),
                    ssh_push_file(0, &host, &src, &remote_path, overwrite).await?,
                ),
            };
            state.audit.record_activity(
                caller,
                target_label,
                "file_push",
                None,
                transport,
                resp.ok,
                resp.denial_reason,
                format!("bytes={} ok={}", resp.bytes_len, resp.ok),
            );
            serde_json::to_value(resp).map_err(|e| e.to_string())
        }
        IpcCommand::FilePull {
            target,
            remote_path,
            local_path,
            overwrite,
        } => {
            let (which, _, _) = resolve_target(state, &target, true).await?;
            let dst = PathBuf::from(&local_path);
            let (transport, target_label, resp) = match which {
                ResolvedTarget::Local => {
                    return Err(
                        "file_pull requires a remote peer or SSH host target".to_owned(),
                    );
                }
                ResolvedTarget::HubRemote(hub, id) => {
                    let lbl = id.to_string();
                    (
                        "quic",
                        lbl,
                        hub.pull_file(id, remote_path, dst, overwrite).await?,
                    )
                }
                ResolvedTarget::LegacyRemote(peer) => {
                    let lbl = peer.remote_device().id.to_string();
                    (
                        "quic",
                        lbl,
                        peer.pull_file(remote_path, dst, overwrite).await?,
                    )
                }
                ResolvedTarget::Ssh(host) => (
                    "ssh",
                    format!("ssh:{host}"),
                    ssh_pull_file(0, &host, &remote_path, &dst, overwrite).await?,
                ),
            };
            state.audit.record_activity(
                caller,
                target_label,
                "file_pull",
                None,
                transport,
                resp.ok,
                resp.denial_reason,
                format!("bytes={} ok={}", resp.bytes_len, resp.ok),
            );
            serde_json::to_value(resp).map_err(|e| e.to_string())
        }
        IpcCommand::Diagnostics => {
            if let Some(hub) = state.active_hub.read().await.clone() {
                let snap = hub.diagnostics().await?;
                return serde_json::to_value(snap).map_err(|e| e.to_string());
            }
            if let Some(app_tx) = state.app_ipc.read().await.clone() {
                let (tx, rx) = oneshot::channel();
                app_tx
                    .send(AppIpcRequest {
                        command: IpcCommand::Diagnostics,
                        reply: tx,
                    })
                    .map_err(|_| "Unbezel app IPC backend closed".to_owned())?;
                return tokio::time::timeout(std::time::Duration::from_secs(10), rx)
                    .await
                    .map_err(|_| "Unbezel app IPC diagnostics timed out after 10s".to_owned())?
                    .map_err(|_| "Unbezel app IPC backend dropped reply".to_owned())?;
            }
            let local_id = state.local_device.read().await.id.as_str().to_owned();
            let connected = usize::from(state.active_peer.read().await.is_some());
            let mut snap = DiagnosticsSnapshot::idle(local_id, connected);
            if let Some(services) = state.services.read().await.clone() {
                snap.capture = services.capture.capture_diagnostics();
                snap.injector = services.injector.injector_diagnostics();
            }
            snap.windows_elevated = unbezel_platform::windows_elevated_input_status();
            snap.log_file_path = state
                .log_store
                .read()
                .await
                .file_path()
                .map(|p| p.display().to_string());
            serde_json::to_value(snap).map_err(|e| e.to_string())
        }
        IpcCommand::Logs {
            target,
            limit,
            include_diagnostics,
        } => {
            let raw_target = target.as_deref().unwrap_or("local");
            let cap = limit.unwrap_or(120).min(500);
            let outcome = dispatch_ipc_logs(state, raw_target, cap, include_diagnostics).await;
            match outcome {
                Ok((target_label, transport, entry_count, payload)) => {
                    state.audit.record_activity(
                        caller,
                        target_label,
                        "logs",
                        None,
                        transport,
                        true,
                        None,
                        format!("returned {entry_count} unbezel-only log entries"),
                    );
                    Ok(payload)
                }
                Err((target_label, transport, denial_reason, err_msg)) => {
                    state.audit.record_activity(
                        caller,
                        target_label,
                        "logs",
                        None,
                        transport,
                        false,
                        denial_reason.or_else(|| infer_denial_reason(&err_msg)),
                        "unbezel-only logs request failed or denied",
                    );
                    Err(err_msg)
                }
            }
        }
        IpcCommand::TraceStart { duration_secs } => {
            let secs = duration_secs.unwrap_or(15).clamp(1, 60);
            let Some(hub) = state.active_hub.read().await.clone() else {
                return Err("no active Unbezel hub runtime for trace capture".to_owned());
            };
            let status = hub.start_trace(secs).await?;
            serde_json::to_value(status).map_err(|e| e.to_string())
        }
        IpcCommand::TraceStop => {
            let Some(hub) = state.active_hub.read().await.clone() else {
                return Err("no active Unbezel hub runtime for trace capture".to_owned());
            };
            let status = hub.stop_trace().await?;
            serde_json::to_value(status).map_err(|e| e.to_string())
        }
        IpcCommand::TraceSnapshot => {
            let Some(hub) = state.active_hub.read().await.clone() else {
                return Err("no active Unbezel hub runtime for trace capture".to_owned());
            };
            let (status, samples, anomalies) = hub.trace_bundle().await?;
            let anomaly_summaries: Vec<_> = anomalies
                .iter()
                .map(crate::telemetry::TraceAnomalySnapshot::to_summary)
                .collect();
            Ok(serde_json::json!({
                "status": status,
                "samples": samples,
                "anomalies": anomaly_summaries,
            }))
        }
        IpcCommand::TraceMark { reason } => {
            let Some(hub) = state.active_hub.read().await.clone() else {
                return Err("no active Unbezel hub runtime for trace capture".to_owned());
            };
            let status = hub
                .mark_trace_anomaly(reason.unwrap_or_else(|| "manual_mark".to_owned()))
                .await?;
            serde_json::to_value(status).map_err(|e| e.to_string())
        }
        IpcCommand::ExportDiagnostics {
            target,
            out_path,
            log_limit,
        } => {
            let report =
                dispatch_ipc_export_diagnostics(state, target, out_path, log_limit).await?;
            state.audit.record_activity(
                caller,
                "local",
                "export_diagnostics",
                None,
                "local_ipc",
                true,
                None,
                format!("exported diagnostic bundle ({} B)", report.bytes),
            );
            serde_json::to_value(report).map_err(|e| e.to_string())
        }
        IpcCommand::SetWorkspaceMode { mode } => {
            let parsed = match mode.trim().to_ascii_lowercase().as_str() {
                "desk" => unbezel_core::WorkspaceMode::Desk,
                "portable" => unbezel_core::WorkspaceMode::Portable,
                other => {
                    return Err(format!(
                        "invalid workspace mode `{other}` (expected `desk` or `portable`)"
                    ));
                }
            };
            let label = match parsed {
                unbezel_core::WorkspaceMode::Desk => "desk",
                unbezel_core::WorkspaceMode::Portable => "portable",
            };
            let response = if let Some(app_tx) = state.app_ipc.read().await.clone() {
                let (tx, rx) = oneshot::channel();
                app_tx
                    .send(AppIpcRequest {
                        command: IpcCommand::SetWorkspaceMode {
                            mode: label.to_owned(),
                        },
                        reply: tx,
                    })
                    .map_err(|_| "Unbezel app IPC backend closed".to_owned())?;
                tokio::time::timeout(std::time::Duration::from_secs(10), rx)
                    .await
                    .map_err(|_| "Unbezel app IPC command timed out after 10s".to_owned())?
                    .map_err(|_| "Unbezel app IPC backend dropped reply".to_owned())??
            } else {
                let hub = state
                    .active_hub
                    .read()
                    .await
                    .clone()
                    .ok_or_else(|| "workspace mode requires running DeskHubRuntime".to_owned())?;
                hub.set_workspace_mode(parsed)?;
                json!({ "ok": true, "workspace_mode": label })
            };
            state.audit.record_activity(
                caller,
                "local",
                "set_workspace_mode",
                None,
                "local",
                true,
                None,
                format!("workspace_mode={label}"),
            );
            Ok(response)
        }
        IpcCommand::WakeDisplay { target, slide_in } => {
            let hub = state
                .active_hub
                .read()
                .await
                .clone()
                .ok_or_else(|| "wake display requires running DeskHubRuntime".to_owned())?;
            let peers = hub.list_peers().await?;
            let t = target.trim();
            let resolved_id = if let Some(fp) = t.strip_prefix("fp:") {
                peers
                    .iter()
                    .find(|p| !fp.is_empty() && p.fingerprint.eq_ignore_ascii_case(fp))
                    .map(|p| p.device.id.clone())
            } else {
                peers
                    .iter()
                    .find(|p| p.device.id.as_str() == t)
                    .map(|p| p.device.id.clone())
            }
            .ok_or_else(|| {
                format!(
                    "{}: unknown target `{target}`",
                    DenialReason::DeviceOffline.as_code()
                )
            })?;
            hub.wake_remote_display(resolved_id.clone(), slide_in)?;
            state.audit.record_activity(
                caller,
                resolved_id.as_str(),
                "wake_display",
                None,
                "quic",
                true,
                None,
                format!("wake requested (slide_in={slide_in})"),
            );
            Ok(json!({ "ok": true, "target": resolved_id.as_str(), "slide_in": slide_in }))
        }
        IpcCommand::Notify {
            app_name,
            app_id,
            notification_id,
            summary,
            unread_count,
            kind,
            target,
        } => {
            let hub = state
                .active_hub
                .read()
                .await
                .clone()
                .ok_or_else(|| "notify requires running DeskHubRuntime".to_owned())?;
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let seq = NEXT_IPC_NOTIFY_SEQ.fetch_add(1, Ordering::Relaxed);
            let resolved_notification_id =
                notification_id.unwrap_or_else(|| format!("cli-{now_ms}-{seq}"));
            let resolved_app_id = app_id.unwrap_or_else(|| derive_cli_app_id(&app_name));
            let notification = DeviceNotification {
                notification_id: resolved_notification_id.clone(),
                app_id: resolved_app_id,
                app_name,
                unread_count,
                summary,
                kind: kind.unwrap_or(NotificationKind::TaskEvent),
                timestamp_ms: now_ms,
            };
            notification
                .validate()
                .map_err(|e| format!("invalid_notification: {e}"))?;

            let resolved_target = if let Some(raw_target) =
                target.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                let peers = hub.list_peers().await?;
                let found = if let Some(fp) = raw_target.strip_prefix("fp:") {
                    peers
                        .iter()
                        .find(|p| {
                            p.connected && !fp.is_empty() && p.fingerprint.eq_ignore_ascii_case(fp)
                        })
                        .map(|p| p.device.id.clone())
                } else {
                    peers
                        .iter()
                        .find(|p| p.connected && p.device.id.as_str() == raw_target)
                        .map(|p| p.device.id.clone())
                }
                .ok_or_else(|| {
                    format!(
                        "{}: unknown or offline target `{raw_target}`",
                        DenialReason::DeviceOffline.as_code()
                    )
                })?;
                Some(found)
            } else {
                None
            };

            let audit_target = resolved_target
                .as_ref()
                .map_or("personal_peers", DeviceId::as_str)
                .to_owned();
            let sent_to = hub
                .publish_device_notification_checked(notification, resolved_target)
                .await?;
            let sent_ids: Vec<String> = sent_to.iter().map(|id| id.as_str().to_owned()).collect();
            // Privacy invariant: NEVER write raw notification summary, app_name, or app_id to logs/audit.
            state.audit.record_activity(
                caller,
                &audit_target,
                "notify",
                None,
                "quic",
                true,
                None,
                format!("sent_count={}", sent_ids.len()),
            );
            Ok(json!({
                "ok": true,
                "notification_id": resolved_notification_id,
                "sent_count": sent_ids.len(),
                "sent_to": sent_ids,
            }))
        }
        IpcCommand::StreamStart {
            target,
            mode,
            max_width,
            display_index,
            audio,
        } => {
            let normalized_mode = match mode.as_deref().map(str::trim) {
                None | Some("") => None,
                Some(raw) => {
                    let norm = match raw.to_ascii_lowercase().as_str() {
                        "hybrid" | "hybrid_adaptive" => "hybrid",
                        "video" | "ultra_low_latency_video" => "video",
                        "sharp" | "sharp_desktop" => "sharp",
                        other => {
                            return Err(format!(
                                "invalid stream mode `{other}` (expected `hybrid`, `video`, or `sharp`)"
                            ));
                        }
                    };
                    Some(norm.to_owned())
                }
            };
            let app_tx = state.app_ipc.read().await.clone().ok_or_else(|| {
                "stream control requires a running Unbezel desktop app".to_owned()
            })?;
            let (tx, rx) = oneshot::channel();
            app_tx
                .send(AppIpcRequest {
                    command: IpcCommand::StreamStart {
                        target: target.clone(),
                        mode: normalized_mode.clone(),
                        max_width,
                        display_index,
                        audio,
                    },
                    reply: tx,
                })
                .map_err(|_| "Unbezel app IPC backend closed".to_owned())?;
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
                .await
                .map_err(|_| "Unbezel app IPC command timed out after 10s".to_owned())?
                .map_err(|_| "Unbezel app IPC backend dropped reply".to_owned())?;
            match outcome {
                Ok(val) => {
                    state.audit.record_activity(
                        caller,
                        &target,
                        "stream_start",
                        None,
                        "local_ipc",
                        true,
                        None,
                        format!(
                            "stream start requested (mode={})",
                            normalized_mode.as_deref().unwrap_or("default")
                        ),
                    );
                    Ok(val)
                }
                Err(err) => {
                    state.audit.record_activity(
                        caller,
                        &target,
                        "stream_start",
                        None,
                        "local_ipc",
                        false,
                        infer_denial_reason(&err),
                        "stream start rejected",
                    );
                    Err(err)
                }
            }
        }
        IpcCommand::StreamStop { target } => {
            let app_tx = state.app_ipc.read().await.clone().ok_or_else(|| {
                "stream control requires a running Unbezel desktop app".to_owned()
            })?;
            let (tx, rx) = oneshot::channel();
            app_tx
                .send(AppIpcRequest {
                    command: IpcCommand::StreamStop {
                        target: target.clone(),
                    },
                    reply: tx,
                })
                .map_err(|_| "Unbezel app IPC backend closed".to_owned())?;
            let val = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
                .await
                .map_err(|_| "Unbezel app IPC command timed out after 10s".to_owned())?
                .map_err(|_| "Unbezel app IPC backend dropped reply".to_owned())??;
            state.audit.record_activity(
                caller,
                target.as_deref().unwrap_or("all"),
                "stream_stop",
                None,
                "local_ipc",
                true,
                None,
                "stream stop requested",
            );
            Ok(val)
        }
        app_cmd @ (IpcCommand::Status
        | IpcCommand::Discovered
        | IpcCommand::StartListen { .. }
        | IpcCommand::Disconnect { .. }
        | IpcCommand::SetLayout { .. }
        | IpcCommand::StreamStats { .. }) => {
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

#[allow(clippy::too_many_lines)]
async fn dispatch_ipc_export_diagnostics(
    state: &DaemonControlState,
    target: Option<String>,
    out_path: Option<String>,
    log_limit: Option<usize>,
) -> Result<crate::diag_bundle::DiagnosticBundleReport, String> {
    let cap = log_limit.unwrap_or(500).clamp(10, 512);
    let hub_opt = state.active_hub.read().await.clone();
    let store = state.log_store.read().await.clone();
    let (local_diagnostics, local_logs, trace_status, trace_samples, trace_anomalies) =
        if let Some(ref hub) = hub_opt {
            let mut diag = hub.diagnostics().await?;
            let logs = hub
                .local_logs(cap)
                .await
                .unwrap_or_else(|_| store.recent(cap));
            let (ts, samples, anomalies) = hub
                .trace_bundle()
                .await
                .unwrap_or_else(|_| (diag.trace_status.clone(), Vec::new(), Vec::new()));
            if diag.log_file_path.is_none() {
                diag.log_file_path = store.file_path().map(|p| p.display().to_string());
            }
            (diag, logs, ts, samples, anomalies)
        } else {
            let local = state.local_device.read().await.clone();
            let mut diag = DiagnosticsSnapshot::idle(local.id.as_str(), 0);
            diag.log_file_path = store.file_path().map(|p| p.display().to_string());
            (
                diag,
                store.recent(cap),
                crate::telemetry::TraceStatus::default(),
                Vec::new(),
                Vec::new(),
            )
        };

    let connected_peers = if let Some(ref hub) = hub_opt {
        hub.list_peers().await.unwrap_or_default()
    } else {
        Vec::new()
    };

    let peer_ids: Vec<DeviceId> = if let Some(raw) = target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
    {
        if raw.eq_ignore_ascii_case("peer") {
            connected_peers
                .first()
                .map_or_default(|p| vec![p.device.id.clone()])
        } else {
            vec![DeviceId::new(raw)]
        }
    } else {
        connected_peers.iter().map(|p| p.device.id.clone()).collect()
    };

    let mut peer_sections = Vec::with_capacity(peer_ids.len());
    if let Some(ref hub) = hub_opt {
        for peer_id in peer_ids {
            match hub
                .remote_diagnostics(peer_id.clone(), true, cap as u32)
                .await
            {
                Ok(resp) => {
                    peer_sections.push(crate::diag_bundle::PeerBundleSection {
                        peer_id: peer_id.as_str().to_owned(),
                        diagnostics_json: resp.diagnostics_json,
                        logs: resp.logs,
                        error: resp.error,
                    });
                }
                Err(err) => {
                    peer_sections.push(crate::diag_bundle::PeerBundleSection {
                        peer_id: peer_id.as_str().to_owned(),
                        diagnostics_json: None,
                        logs: Vec::new(),
                        error: Some(err),
                    });
                }
            }
        }
    }

    let net_doctor = tokio::task::spawn_blocking(crate::diag_bundle::collect_net_doctor_json)
        .await
        .ok();
    let dest_path = match out_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => PathBuf::from(raw),
        None => crate::diag_bundle::default_diag_export_dir()
            .join(crate::diag_bundle::default_diag_bundle_filename()),
    };

    let input = crate::diag_bundle::DiagnosticBundleInput {
        exported_at_ms: crate::diag_bundle::now_epoch_ms(),
        local_diagnostics,
        local_logs,
        net_doctor,
        peers: peer_sections,
        trace_status,
        trace_samples,
        trace_anomalies,
    };

    tokio::task::spawn_blocking(move || {
        crate::diag_bundle::write_diagnostic_bundle(&dest_path, &input)
    })
    .await
    .map_err(|e| format!("diagnostic bundle export task failed: {e}"))?
}

#[allow(clippy::too_many_lines)]
async fn dispatch_ipc_logs(
    state: &DaemonControlState,
    raw_target: &str,
    cap: usize,
    include_diagnostics: bool,
) -> Result<(String, &'static str, usize, Value), (String, &'static str, Option<DenialReason>, String)>
{
    let (which, hub_opt, _) = resolve_target(state, raw_target, false)
        .await
        .map_err(|e| (raw_target.to_owned(), "ipc", infer_denial_reason(&e), e))?;
    match which {
        ResolvedTarget::Local => {
            let store = state.log_store.read().await.clone();
            let log_file_path = store.file_path().map(|p| p.display().to_string());
            let (diag_val, logs) = if let Some(hub) = hub_opt {
                let diag = if include_diagnostics {
                    let snap = hub
                        .diagnostics()
                        .await
                        .map_err(|e| ("local".to_owned(), "local", None, e))?;
                    Some(
                        serde_json::to_value(snap)
                            .map_err(|e| ("local".to_owned(), "local", None, e.to_string()))?,
                    )
                } else {
                    None
                };
                let hub_logs = hub
                    .local_logs(cap)
                    .await
                    .map_err(|e| ("local".to_owned(), "local", None, e))?;
                let logs = if hub_logs.is_empty() {
                    store.recent(cap)
                } else {
                    hub_logs
                };
                (diag, logs)
            } else {
                let diag = if include_diagnostics {
                    let local_id = state.local_device.read().await.id.as_str().to_owned();
                    let connected = usize::from(state.active_peer.read().await.is_some());
                    let mut snap = DiagnosticsSnapshot::idle(local_id, connected);
                    if let Some(services) = state.services.read().await.clone() {
                        snap.capture = services.capture.capture_diagnostics();
                        snap.injector = services.injector.injector_diagnostics();
                    }
                    snap.windows_elevated = unbezel_platform::windows_elevated_input_status();
                    snap.log_file_path.clone_from(&log_file_path);
                    Some(
                        serde_json::to_value(snap)
                            .map_err(|e| ("local".to_owned(), "local", None, e.to_string()))?,
                    )
                } else {
                    None
                };
                (diag, store.recent(cap))
            };
            let count = logs.len();
            Ok((
                "local".to_owned(),
                "local",
                count,
                json!({
                    "target": "local",
                    "scope": "unbezel_only",
                    "log_file_path": log_file_path,
                    "diagnostics": diag_val,
                    "logs": logs,
                }),
            ))
        }
        ResolvedTarget::HubRemote(hub, id) => {
            let lbl = id.as_str().to_owned();
            let resp = hub
                .remote_diagnostics(id.clone(), cap > 0, cap as u32)
                .await
                .map_err(|e| (lbl.clone(), "quic", infer_denial_reason(&e), e))?;
            if !resp.ok {
                let code = resp
                    .denial_reason
                    .map_or("denied", DenialReason::as_code);
                let msg = resp
                    .error
                    .unwrap_or_else(|| "remote diagnostics/logs denied".to_owned());
                return Err((lbl, "quic", resp.denial_reason, format!("{code}: {msg}")));
            }
            let diag_val = if include_diagnostics {
                resp.diagnostics_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
            } else {
                None
            };
            let count = resp.logs.len();
            Ok((
                lbl,
                "quic",
                count,
                json!({
                    "target": id.as_str(),
                    "scope": "unbezel_only",
                    "diagnostics": diag_val,
                    "logs": resp.logs,
                }),
            ))
        }
        ResolvedTarget::LegacyRemote(_) => Err((
            raw_target.to_owned(),
            "quic",
            Some(DenialReason::PlatformUnsupported),
            format!(
                "{}: remote Unbezel logs require the multi-peer desktop hub runtime",
                DenialReason::PlatformUnsupported.as_code()
            ),
        )),
        ResolvedTarget::Ssh(host) => Err((
            format!("ssh:{host}"),
            "ssh",
            Some(DenialReason::PlatformUnsupported),
            format!(
                "{}: SSH-only host `{host}` does not expose Unbezel internal logs",
                DenialReason::PlatformUnsupported.as_code()
            ),
        )),
    }
}

fn infer_denial_reason(msg: &str) -> Option<DenialReason> {
    if msg.contains("user_denied") || msg.contains("disabled") {
        Some(DenialReason::UserDenied)
    } else if msg.contains("platform_unsupported") {
        Some(DenialReason::PlatformUnsupported)
    } else if msg.contains("os_permission_missing") {
        Some(DenialReason::OsPermissionMissing)
    } else if msg.contains("path_out_of_bounds") {
        Some(DenialReason::PathOutOfBounds)
    } else if msg.contains("caller_revoked") {
        Some(DenialReason::CallerRevoked)
    } else if msg.contains("device_offline") || msg.contains("not connected") {
        Some(DenialReason::DeviceOffline)
    } else {
        None
    }
}

fn build_ssh_capability_report(host: &str) -> DeviceCapabilityReport {
    DeviceCapabilityReport {
        device_id: DeviceId::new(format!("ssh:{host}")),
        platform: Platform::Linux,
        fingerprint: format!("ssh:{host}"),
        trusted: true,
        identity_changed: false,
        policy: PermissionPolicy {
            screenshot: false,
            input: false,
            clipboard: false,
            file_read: true,
            file_write: true,
            command_exec: true,
            allowed_file_roots: Vec::new(),
        },
        capabilities: vec![
            CapabilityStatus {
                capability: CapabilityKind::Screenshot,
                available: false,
                reason: Some(DenialReason::PlatformUnsupported),
                detail: Some("SSH-only host does not provide desktop screenshot".to_owned()),
            },
            CapabilityStatus {
                capability: CapabilityKind::Input,
                available: false,
                reason: Some(DenialReason::PlatformUnsupported),
                detail: Some("SSH-only host does not provide GUI input".to_owned()),
            },
            CapabilityStatus {
                capability: CapabilityKind::Clipboard,
                available: false,
                reason: Some(DenialReason::PlatformUnsupported),
                detail: Some("SSH-only host does not provide clipboard sync".to_owned()),
            },
            CapabilityStatus {
                capability: CapabilityKind::FileRead,
                available: true,
                reason: None,
                detail: Some("via standard scp".to_owned()),
            },
            CapabilityStatus {
                capability: CapabilityKind::FileWrite,
                available: true,
                reason: None,
                detail: Some("via standard scp".to_owned()),
            },
            CapabilityStatus {
                capability: CapabilityKind::CommandExec,
                available: true,
                reason: None,
                detail: Some("via standard ssh (~/.ssh/config)".to_owned()),
            },
        ],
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
    let json_bytes = serde_json::to_vec_pretty(info).map_err(|e| e.to_string())?;
    write_atomic(path, &json_bytes)
        .map_err(|e| format!("write control file `{}` failed: {e}", path.display()))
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

        let diag = call_daemon(IpcCommand::Diagnostics, Some(&ctl_path))
            .await
            .expect("diagnostics");
        assert_eq!(diag["local_device_id"], "mac-test");
        assert_eq!(diag["ring_capacity"], crate::DEFAULT_FLIGHT_RING_CAPACITY);
        assert!(diag["counters"].is_object());

        guard.shutdown();
        assert!(!ctl_path.exists());
    }

    #[tokio::test]
    async fn ipc_loopback_server_serves_unbezel_only_logs_and_audits() {
        let (_mock, bundle) = MockPlatform::create();
        let (services, _rx) = split_platform_bundle(bundle).expect("split");
        let local_device = DeviceInfo::new(
            DeviceId::new("mac-logs"),
            "Mac Logs",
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
        state
            .log_store
            .read()
            .await
            .record("perf", "input", "ipc log test sample");
        let ctl_path = std::env::temp_dir().join(format!(
            "unbezel-runtime-ipc-logs-test-{}.json",
            std::process::id()
        ));
        let guard = start_ipc_server(Arc::clone(&state), 0, ctl_path.clone())
            .await
            .expect("start ipc");

        let logs = call_daemon(
            IpcCommand::Logs {
                target: Some("local".to_owned()),
                limit: Some(20),
                include_diagnostics: true,
            },
            Some(&ctl_path),
        )
        .await
        .expect("logs");
        assert_eq!(logs["scope"], "unbezel_only");
        assert_eq!(logs["target"], "local");
        assert_eq!(logs["logs"][0]["message"], "ipc log test sample");
        assert_eq!(logs["diagnostics"]["local_device_id"], "mac-logs");

        let activity = state.audit.recent_activity(5);
        assert!(activity.iter().any(|r| r.operation == "logs" && r.ok));

        // Unknown/offline target must fail AND still record a failed audit activity entry.
        let err = call_daemon(
            IpcCommand::Logs {
                target: Some("offline-peer".to_owned()),
                limit: Some(10),
                include_diagnostics: true,
            },
            Some(&ctl_path),
        )
        .await
        .unwrap_err();
        assert!(err.contains("device_offline"));
        let activity2 = state.audit.recent_activity(5);
        assert!(
            activity2
                .iter()
                .any(|r| r.operation == "logs" && !r.ok && r.target_device == "offline-peer"),
            "failed log requests must also be audited: {activity2:?}"
        );

        guard.shutdown();
        assert!(!ctl_path.exists());
    }

    #[tokio::test]
    async fn ipc_workspace_mode_delegates_to_app_ipc_when_hub_is_idle_and_validates_mode() {
        let local_device = DeviceInfo::new(
            DeviceId::new("mac-idle"),
            "Mac Idle",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1728, 1117, 14.2, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let state = Arc::new(DaemonControlState::new(local_device, true, None));
        let (app_tx, mut app_rx) = mpsc::unbounded_channel::<AppIpcRequest>();
        *state.app_ipc.write().await = Some(app_tx);

        // Simulated idle desktop app handler (no DeskHubRuntime active!).
        let app_task = tokio::spawn(async move {
            let mut seen_modes = Vec::new();
            while let Some(req) = app_rx.recv().await {
                if let IpcCommand::SetWorkspaceMode { mode } = req.command {
                    seen_modes.push(mode.clone());
                    let _ = req
                        .reply
                        .send(Ok(json!({ "ok": true, "workspace_mode": mode })));
                }
            }
            seen_modes
        });

        let ctl_path = std::env::temp_dir().join(format!(
            "unbezel-runtime-ipc-wsmode-test-{}.json",
            std::process::id()
        ));
        let guard = start_ipc_server(Arc::clone(&state), 0, ctl_path.clone())
            .await
            .expect("start ipc");

        // 1. Valid mode delegates to app_ipc even with active_hub == None.
        let resp = call_daemon(
            IpcCommand::SetWorkspaceMode {
                mode: "Portable".to_owned(),
            },
            Some(&ctl_path),
        )
        .await
        .expect("workspace-mode portable must succeed when desktop app is idle");
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["workspace_mode"], "portable");

        // 2. Invalid mode fails validation before hitting app_ipc.
        let err = call_daemon(
            IpcCommand::SetWorkspaceMode {
                mode: "bogus".to_owned(),
            },
            Some(&ctl_path),
        )
        .await
        .unwrap_err();
        assert!(err.contains("invalid workspace mode"), "got: {err}");

        // 3. Clearing app_ipc with active_hub == None falls back cleanly to hub error.
        *state.app_ipc.write().await = None;
        let seen = app_task.await.unwrap();
        assert_eq!(seen, vec!["portable".to_owned()]);

        let err_no_hub = call_daemon(
            IpcCommand::SetWorkspaceMode {
                mode: "desk".to_owned(),
            },
            Some(&ctl_path),
        )
        .await
        .unwrap_err();
        assert!(
            err_no_hub.contains("DeskHubRuntime"),
            "headless fallback without hub must report missing DeskHubRuntime, got: {err_no_hub}"
        );

        let activity = state.audit.recent_activity(5);
        assert!(
            activity
                .iter()
                .any(|r| r.operation == "set_workspace_mode" && r.ok),
            "set_workspace_mode must be audited: {activity:?}"
        );

        guard.shutdown();
        assert!(!ctl_path.exists());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn ipc_stream_control_validates_mode_delegates_to_app_and_audits() {
        let local_device = DeviceInfo::new(
            DeviceId::new("mac-stream-ipc"),
            "Mac Stream IPC",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1728, 1117, 14.2, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let state = Arc::new(DaemonControlState::new(local_device, true, None));
        let (app_tx, mut app_rx) = mpsc::unbounded_channel::<AppIpcRequest>();
        *state.app_ipc.write().await = Some(app_tx);

        let app_task = tokio::spawn(async move {
            let mut ops = Vec::new();
            while let Some(req) = app_rx.recv().await {
                match req.command {
                    IpcCommand::StreamStart {
                        target,
                        mode,
                        max_width,
                        display_index,
                        audio,
                    } => {
                        ops.push(format!(
                            "start:{target}:{}:{:?}:{:?}:{:?}",
                            mode.as_deref().unwrap_or("default"),
                            max_width,
                            display_index,
                            audio
                        ));
                        let _ = req.reply.send(Ok(json!({
                            "ok": true,
                            "target": target,
                            "state": "starting"
                        })));
                    }
                    IpcCommand::StreamStats { target } => {
                        ops.push(format!("stats:{}", target.as_deref().unwrap_or("all")));
                        let _ = req.reply.send(Ok(json!({
                            "streams": [{ "target": "qianding", "state": "active", "gpu_cpu_switches": 0 }]
                        })));
                    }
                    IpcCommand::StreamStop { target } => {
                        ops.push(format!("stop:{}", target.as_deref().unwrap_or("all")));
                        let _ = req.reply.send(Ok(json!({ "ok": true })));
                    }
                    other => {
                        let _ = req.reply.send(Err(format!("unexpected: {other:?}")));
                    }
                }
            }
            ops
        });

        let ctl_path = std::env::temp_dir().join(format!(
            "unbezel-runtime-ipc-stream-test-{}.json",
            std::process::id()
        ));
        let guard = start_ipc_server(Arc::clone(&state), 0, ctl_path.clone())
            .await
            .expect("start ipc");

        let bad = call_daemon(
            IpcCommand::StreamStart {
                target: "qianding".to_owned(),
                mode: Some("bogus".to_owned()),
                max_width: None,
                display_index: None,
                audio: None,
            },
            Some(&ctl_path),
        )
        .await
        .unwrap_err();
        assert!(bad.contains("invalid stream mode"), "got: {bad}");

        let started = call_daemon(
            IpcCommand::StreamStart {
                target: "qianding".to_owned(),
                mode: Some("Hybrid_Adaptive".to_owned()),
                max_width: Some(2560),
                display_index: Some(0),
                audio: Some(false),
            },
            Some(&ctl_path),
        )
        .await
        .expect("stream start");
        assert_eq!(started["ok"], true);
        assert_eq!(started["state"], "starting");

        let stats = call_daemon(
            IpcCommand::StreamStats {
                target: Some("qianding".to_owned()),
            },
            Some(&ctl_path),
        )
        .await
        .expect("stream stats");
        assert_eq!(stats["streams"][0]["gpu_cpu_switches"], 0);

        let stopped = call_daemon(
            IpcCommand::StreamStop {
                target: Some("qianding".to_owned()),
            },
            Some(&ctl_path),
        )
        .await
        .expect("stream stop");
        assert_eq!(stopped["ok"], true);

        *state.app_ipc.write().await = None;
        let seen = app_task.await.unwrap();
        assert_eq!(
            seen,
            vec![
                "start:qianding:hybrid:Some(2560):Some(0):Some(false)".to_owned(),
                "stats:qianding".to_owned(),
                "stop:qianding".to_owned(),
            ]
        );

        let activity = state.audit.recent_activity(10);
        assert!(
            activity
                .iter()
                .any(|r| r.operation == "stream_start" && r.ok)
        );
        assert!(
            activity
                .iter()
                .any(|r| r.operation == "stream_stop" && r.ok)
        );

        guard.shutdown();
        assert!(!ctl_path.exists());
    }
}
