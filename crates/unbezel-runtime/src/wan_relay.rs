//! Reusable cross-WAN relay presence, on-demand UBR3/QUIC dialer, inbound auto-answer,
//! P2P NAT hole-punching upgrade, connectivity probing, and `unbezel-relay://` URI helper.
//!
//! Designed to be shared directly by desktop (`unbezel-app`) and mobile (`mobile_space.rs`)
//! without duplicating TLS pin + bearer token auth, presence heartbeat handling, reachability
//! filtering, or QUIC/P2P session admission.
//!
//! Security invariants:
//! - Only already-paired, non-paused [`PersonalSpace`] members can appear in reachability,
//!   dial out, auto-answer inbound rendezvous, or negotiate P2P hole-punching.
//! - [`WanRelaySecret`] never prints raw bearer tokens in `Debug`, snapshots, or error strings,
//!   and persists via `storage::write_atomic` (mode `0600` on Unix).

use std::{
    collections::{HashMap, HashSet},
    fmt,
    io::Write,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{self, Instant, MissedTickBehavior},
};
use unbezel_proto::{DeviceId, DeviceInfo, WanP2pSignal};
use unbezel_transport::{
    ConnectionPath, NodeIdentity, P2pDiscoveryOptions, P2pPathBundle, P2pPunchOptions, P2pV2Secret,
    PeerFingerprint, PeerSession, PunchRole, QuicConfig, QuicNode, RelayControlEndpoint,
    RelayPresenceClient, RelayPresenceEvent, RelayPresenceHandle, RelayProbeReport,
    RelayProfileUri, TrustStore, generate_p2p_punch_token, probe_relay_endpoint,
    storage::{data_dir, write_atomic, write_atomic_with},
};

use crate::{
    personal::PersonalSpace,
    telemetry::{P2pAttemptOutcome, P2pAttemptRecord},
};

const RELAY_DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const RELAY_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const RELAY_LEASE_TTL_SECS: u32 = 3600;
const P2P_STUN_TIMEOUT: Duration = Duration::from_millis(2500);
const P2P_PUNCH_TIMEOUT: Duration = Duration::from_secs(4);
const P2P_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);
const P2P_PENDING_OFFER_TTL: Duration = Duration::from_secs(8);
const P2P_MAX_AUTO_FAILURES: u32 = 3;
const DRIVE_TICK_INTERVAL: Duration = Duration::from_millis(500);

/// Non-secret cross-WAN relay settings safe to persist in regular JSON config files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WanRelayConfig {
    pub enabled: bool,
    /// `"custom"` (self-hosted node) or `"official"`.
    pub mode: String,
    /// Relay TLS 1.3 control address (`host:port`, e.g. `relay.example.com:44781`).
    pub control_addr: String,
    /// 64-character lowercase hex SHA-256 fingerprint of the relay's TLS certificate.
    pub tls_sha256_pin: String,
    /// Optional user-facing node label.
    pub node_name: String,
    /// When `true`, keep peers dormant in the workspace map and dial UBR3/QUIC only on demand.
    pub on_demand_only: bool,
    /// Whether personal clipboard auto-sync is allowed over WAN connections.
    pub sync_clipboard_over_wan: bool,
    /// Automatically upgrade WAN sessions back to direct LAN when discovered locally.
    pub auto_upgrade_lan: bool,
    /// Attempt seamless STUN + UDP hole-punch upgrade from Relay to direct WAN P2P.
    pub enable_p2p: bool,
}

impl Default for WanRelayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "custom".to_owned(),
            control_addr: String::new(),
            tls_sha256_pin: String::new(),
            node_name: String::new(),
            on_demand_only: true,
            sync_clipboard_over_wan: false,
            auto_upgrade_lan: true,
            enable_p2p: true,
        }
    }
}

impl WanRelayConfig {
    /// Normalizes whitespace, casing, and mode values in-place.
    pub fn normalize(&mut self) {
        self.mode = if self.mode.trim().eq_ignore_ascii_case("official") {
            "official".to_owned()
        } else {
            "custom".to_owned()
        };
        self.control_addr = self.control_addr.trim().to_owned();
        self.tls_sha256_pin = self.tls_sha256_pin.trim().to_ascii_lowercase();
        self.node_name = self.node_name.trim().to_owned();
    }

    pub fn is_control_addr_valid(&self) -> bool {
        is_valid_control_addr(&self.control_addr)
    }

    pub fn is_pin_valid(&self) -> bool {
        is_valid_tls_pin(&self.tls_sha256_pin)
    }

    /// Loads config from `path`, returning `Default` if the file does not exist yet.
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        if !path.try_exists().map_err(|e| e.to_string())? {
            return Ok(Self::default());
        }
        let bytes = std::fs::read(path).map_err(|e| format!("读取跨网配置失败: {e}"))?;
        let mut cfg: Self =
            serde_json::from_slice(&bytes).map_err(|e| format!("解析跨网配置失败: {e}"))?;
        cfg.normalize();
        Ok(cfg)
    }

    /// Atomically persists config to `path` via `storage::write_atomic`.
    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        let mut normalized = self.clone();
        normalized.normalize();
        let bytes = serde_json::to_vec_pretty(&normalized)
            .map_err(|e| format!("序列化跨网配置失败: {e}"))?;
        write_atomic(path, &bytes).map_err(|e| format!("保存跨网配置失败: {e}"))
    }
}

/// Redacted bearer token store for relay authentication.
///
/// Never prints the raw token in `Debug` output and persists with restricted permissions.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WanRelaySecret {
    bearer_token: String,
}

impl fmt::Debug for WanRelaySecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.has_token() {
            f.write_str("WanRelaySecret([REDACTED])")
        } else {
            f.write_str("WanRelaySecret(<empty>)")
        }
    }
}

impl WanRelaySecret {
    /// Creates a new validated secret wrapper (empty string clears the token).
    pub fn new(raw_token: &str) -> Result<Self, String> {
        let mut secret = Self::default();
        secret.set_token(raw_token)?;
        Ok(secret)
    }

    pub fn has_token(&self) -> bool {
        !self.bearer_token.trim().is_empty()
    }

    pub fn token(&self) -> &str {
        self.bearer_token.trim()
    }

    /// Validates and updates the bearer token (rejecting whitespace/control characters).
    pub fn set_token(&mut self, raw_token: &str) -> Result<(), String> {
        let trimmed = raw_token.trim();
        if !trimmed.is_empty() && !is_valid_bearer_token(trimmed) {
            return Err("账号访问凭据不能包含空白或控制字符".to_owned());
        }
        trimmed.clone_into(&mut self.bearer_token);
        Ok(())
    }

    /// Default secret path inside `storage::data_dir()` (`relay-secret.json`).
    pub fn default_path() -> PathBuf {
        data_dir().join("relay-secret.json")
    }

    /// Loads secret from `path`, returning an empty secret if the file does not exist.
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        if !path.try_exists().map_err(|e| e.to_string())? {
            return Ok(Self::default());
        }
        let bytes = std::fs::read(path).map_err(|e| format!("读取中继凭据失败: {e}"))?;
        let mut secret: Self =
            serde_json::from_slice(&bytes).map_err(|e| format!("解析中继凭据失败: {e}"))?;
        secret.bearer_token = secret.bearer_token.trim().to_owned();
        Ok(secret)
    }

    /// Atomically persists secret via `storage::write_atomic_with`, enforcing mode `0600` on
    /// the staging file strictly before writing token bytes or renaming into place on Unix.
    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        let bytes =
            serde_json::to_vec_pretty(self).map_err(|e| format!("序列化中继凭据失败: {e}"))?;
        write_atomic_with(path, |out| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                out.get_ref()
                    .set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            out.write_all(&bytes)
        })
        .map_err(|e| format!("保存中继凭据失败: {e}"))?;
        Ok(())
    }
}

/// Parses an `unbezel-relay://host:port?pin=<64hex>&token=<secret>[&name=<label>]` profile URI.
pub fn parse_relay_uri(uri: &str) -> Result<RelayProfileUri, String> {
    RelayProfileUri::parse(uri)
}

/// Applies a parsed `unbezel-relay://` URI into `(WanRelayConfig, WanRelaySecret)`.
pub fn apply_relay_uri(
    config: &mut WanRelayConfig,
    secret: &mut WanRelaySecret,
    uri: &str,
) -> Result<RelayProfileUri, String> {
    let parsed = parse_relay_uri(uri)?;
    "custom".clone_into(&mut config.mode);
    config.control_addr.clone_from(&parsed.control_addr);
    config.tls_sha256_pin.clone_from(&parsed.tls_sha256_pin);
    config.node_name = parsed.name.clone().unwrap_or_default();
    config.normalize();
    secret.set_token(&parsed.bearer_token)?;
    Ok(parsed)
}

/// Formats `(WanRelayConfig, WanRelaySecret)` back into a shareable `unbezel-relay://` URI.
pub fn format_relay_uri(
    config: &WanRelayConfig,
    secret: &WanRelaySecret,
) -> Result<String, String> {
    let endpoint = build_relay_endpoint(config, secret)?;
    let name = config.node_name.trim();
    let profile = RelayProfileUri {
        control_addr: endpoint.control_addr,
        tls_sha256_pin: endpoint.tls_sha256_pin,
        bearer_token: endpoint.bearer_token,
        name: (!name.is_empty()).then(|| name.to_owned()),
    };
    Ok(profile.to_uri())
}

/// Builds a validated [`RelayControlEndpoint`] from saved config + secret (ignoring `enabled`).
pub fn build_relay_endpoint(
    config: &WanRelayConfig,
    secret: &WanRelaySecret,
) -> Result<RelayControlEndpoint, String> {
    build_relay_endpoint_for_probe(
        config,
        secret,
        None,
        None,
        None,
    )
}

/// Builds a validated [`RelayControlEndpoint`] allowing optional unsaved draft field overrides
/// for live connectivity probing.
pub fn build_relay_endpoint_for_probe(
    config: &WanRelayConfig,
    secret: &WanRelaySecret,
    control_addr: Option<&str>,
    tls_sha256_pin: Option<&str>,
    bearer_token: Option<&str>,
) -> Result<RelayControlEndpoint, String> {
    let addr = control_addr
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(config.control_addr.trim());
    if !is_valid_control_addr(addr) {
        return Err("请填写有效的中继控制地址（格式如 host:44781，不能含空白或换行）".to_owned());
    }
    let pin = tls_sha256_pin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(config.tls_sha256_pin.trim());
    if !is_valid_tls_pin(pin) {
        return Err("TLS 证书 SHA-256 指纹需为 64 位十六进制字符".to_owned());
    }
    let token = bearer_token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(secret.token());
    if token.is_empty() || !is_valid_bearer_token(token) {
        return Err(
            "请填写有效的账号访问凭据（不能含空白或换行），或先导入 unbezel-relay:// 链接"
                .to_owned(),
        );
    }
    Ok(RelayControlEndpoint {
        control_addr: addr.to_owned(),
        bearer_token: token.to_owned(),
        tls_sha256_pin: pin.to_ascii_lowercase(),
    })
}

/// Returns the pinned personal-resume `QuicConfig` required for relay/P2P handshakes.
pub fn relay_node_quic_config() -> QuicConfig {
    let mut cfg = QuicConfig::app_listener();
    cfg.accept_personal_links = true;
    cfg.require_signed_links = true;
    cfg.accept_table_links = false;
    cfg
}

/// Replaces any accidental occurrence of `token` in `input` with `[REDACTED]`.
pub fn redact_relay_secret(input: &str, token: &str) -> String {
    let tok = token.trim();
    if tok.is_empty() {
        return input.to_owned();
    }
    input.replace(tok, "[REDACTED]")
}

/// Maps low-level relay/TLS/UDP errors into concise user-facing Chinese diagnostics.
pub fn format_relay_error(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("401") || lower.contains("403") || lower.contains("unauthorized") {
        "账号凭据无效或已过期，请在「设置 → 跨网连接」核对".to_owned()
    } else if lower.contains("waiting for peer") {
        "对端未应答中继握手（可能已离线或未启用跨网连接）".to_owned()
    } else if lower.contains("udp") && lower.contains("timed out") {
        "UDP 路径验证超时，当前网络可能限制了 UDP 出站".to_owned()
    } else if lower.contains("badsignature") || lower.contains("certificate") {
        "中继节点 TLS 证书指纹不匹配".to_owned()
    } else if lower.contains("timed out") {
        "连接中继节点超时，请检查网络或节点地址".to_owned()
    } else if lower.contains("trusted peer") {
        "目标设备不在个人空间信任名册中".to_owned()
    } else {
        raw.to_owned()
    }
}

fn is_valid_control_addr(addr: &str) -> bool {
    let s = addr.trim();
    !s.is_empty() && s.contains(':') && !s.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn is_valid_tls_pin(pin: &str) -> bool {
    let s = pin.trim();
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_bearer_token(token: &str) -> bool {
    !token.is_empty() && !token.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

/// High-level state of the relay presence connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WanRelayConnectionState {
    #[default]
    Disabled,
    Unconfigured,
    Connecting,
    Ready,
    AuthFailed,
    UdpBlocked,
    Error,
}

impl WanRelayConnectionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Unconfigured => "unconfigured",
            Self::Connecting => "connecting",
            Self::Ready => "ready",
            Self::AuthFailed => "auth_failed",
            Self::UdpBlocked => "udp_blocked",
            Self::Error => "error",
        }
    }
}

/// Snapshot of the relay control connection health and online personal member count.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WanRelayStatus {
    pub state: WanRelayConnectionState,
    pub tls_rtt_ms: Option<f64>,
    pub udp_rtt_ms: Option<f64>,
    pub error: Option<String>,
    pub online_peer_count: usize,
}

/// Reachability state for a single Personal Space peer on the relay presence plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WanPeerStatus {
    Reachable,
    Connecting,
    Failed,
}

/// Reachable Personal Space peer entry reported by [`WanRelayClient`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WanPeerReachability {
    /// Lowercase 64-hex peer TLS SHA-256 fingerprint.
    pub fingerprint: String,
    pub status: WanPeerStatus,
    pub detail: Option<String>,
}

/// Combined snapshot returned by [`WanRelayClient::snapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WanRelaySnapshot {
    pub config: WanRelayConfig,
    pub has_token: bool,
    pub status: WanRelayStatus,
    pub peers: Vec<WanPeerReachability>,
}

/// Events emitted by [`WanRelayClient`] to its hosting desktop or mobile runtime.
#[derive(Debug)]
pub enum WanRelayEvent {
    StatusChanged(WanRelayStatus),
    ReachabilityChanged(Vec<WanPeerReachability>),
    /// A Personal Space peer completed mTLS QUIC + `PersonalSpace::admit` over Relay or P2P `DirectWan`.
    SessionEstablished {
        fingerprint: String,
        session: Box<PeerSession>,
        via_p2p: bool,
        manual: bool,
    },
    /// An outbound on-demand or auto relay dial failed.
    DialFailed {
        fingerprint: String,
        manual: bool,
        error: String,
    },
    /// Outbound P2P NAT hole-punching signal to forward over the active mTLS control stream.
    P2pSignalOutbound {
        peer_id: DeviceId,
        signal: WanP2pSignal,
    },
    /// A P2P direct WAN upgrade attempt failed (relay session remains uninterrupted).
    P2pUpgradeFailed {
        peer_id: DeviceId,
        fingerprint: String,
        error: String,
    },
    /// Privacy-safe telemetry record for a completed, failed, rejected, expired, or deferred P2P
    /// upgrade attempt (forwarded to `DeskHubClient::record_p2p_attempt` for diagnostic bundles).
    P2pAttemptRecorded(Box<P2pAttemptRecord>),
    /// Result of an on-demand TLS + bearer auth + UDP relay connectivity probe.
    ProbeFinished {
        matches_active: bool,
        report: RelayProbeReport,
    },
}

enum RelayCmd {
    UpdateConfig {
        config: WanRelayConfig,
        secret: Option<WanRelaySecret>,
    },
    SyncPersonalRoster,
    DialPeer {
        fingerprint: String,
        manual: bool,
    },
    ProbeEndpoint {
        override_endpoint: Option<RelayControlEndpoint>,
    },
    MarkPeerConnected {
        fingerprint: String,
        path: ConnectionPath,
    },
    MarkPeerDisconnected {
        fingerprint: String,
    },
    SetPeerBusy {
        fingerprint: String,
        busy: bool,
    },
    NotifyP2pReady {
        peer_id: DeviceId,
        fingerprint: String,
        relay_udp_addr: SocketAddr,
    },
    HandleP2pSignal {
        from: DeviceId,
        fingerprint: String,
        relay_udp_addr: Option<SocketAddr>,
        supports_symmetric_v2: bool,
        peer_observed_ip: Option<IpAddr>,
        symmetric_v2_secret: Option<P2pV2Secret>,
        signal: WanP2pSignal,
    },
    SetPaused(bool),
    GetSnapshot {
        reply: oneshot::Sender<WanRelaySnapshot>,
    },
    GetActiveEndpoint {
        reply: oneshot::Sender<Option<RelayControlEndpoint>>,
    },
    Shutdown,
}

enum InternalMsg {
    Presence {
        presence_gen: u64,
        event: RelayPresenceEvent,
    },
    DialFinished {
        dial_gen: u64,
        fp: String,
        manual: bool,
        result: Result<PeerSession, String>,
    },
    ProbeFinished {
        presence_gen: u64,
        matches_active: bool,
        report: RelayProbeReport,
    },
    P2pOfferReady {
        dial_gen: u64,
        fp: String,
        peer_id: DeviceId,
        attempt_id: u64,
        stun_addr: SocketAddr,
        duration_ms: u64,
        result: Result<Box<P2pPathBundle>, String>,
    },
    P2pUpgradeFinished {
        dial_gen: u64,
        fp: String,
        peer_id: DeviceId,
        record: Box<P2pAttemptRecord>,
        result: Result<PeerSession, String>,
    },
}

struct RetryBackoff {
    next: Option<Instant>,
    failures: u32,
}

struct PendingP2pOffer {
    attempt_id: u64,
    peer_id: DeviceId,
    bundle: P2pPathBundle,
    created_at: Instant,
}

/// Cloneable async handle managing cross-WAN relay presence, on-demand dialing, inbound
/// auto-answer, and P2P NAT hole-punching upgrades for a [`PersonalSpace`].
#[derive(Clone)]
pub struct WanRelayClient {
    cmd_tx: mpsc::UnboundedSender<RelayCmd>,
}

impl fmt::Debug for WanRelayClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WanRelayClient").finish_non_exhaustive()
    }
}

/// Owning handle returned by [`WanRelayClient::spawn`] carrying both the cloneable client
/// and the event receiver stream.
pub struct WanRelayHandle {
    pub client: WanRelayClient,
    pub events: mpsc::UnboundedReceiver<WanRelayEvent>,
    task: JoinHandle<()>,
}

impl fmt::Debug for WanRelayHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WanRelayHandle").finish_non_exhaustive()
    }
}

impl WanRelayHandle {
    pub fn client(&self) -> WanRelayClient {
        self.client.clone()
    }

    pub async fn shutdown(self) {
        self.client.shutdown();
        let _ = self.task.await;
    }
}

impl WanRelayClient {
    /// Spawns a self-contained WAN relay presence and dialer actor on the current Tokio runtime.
    pub fn spawn(
        local_device: DeviceInfo,
        identity: NodeIdentity,
        space: PersonalSpace,
        mut config: WanRelayConfig,
        secret: WanRelaySecret,
    ) -> WanRelayHandle {
        config.normalize();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let actor = WanRelayActor::new(local_device, identity, space, config, secret, event_tx);
        let task = tokio::spawn(actor.run(cmd_rx));
        WanRelayHandle {
            client: Self { cmd_tx },
            events: event_rx,
            task,
        }
    }

    /// Live-updates relay configuration (and optionally bearer secret), reconnecting presence if needed.
    pub fn update_config(
        &self,
        config: WanRelayConfig,
        secret: Option<WanRelaySecret>,
    ) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::UpdateConfig { config, secret })
            .map_err(|_| "wan relay actor closed".to_owned())
    }

    /// Recomputes the reachable peer map against the current `PersonalSpace` roster.
    pub fn sync_personal_roster(&self) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::SyncPersonalRoster)
            .map_err(|_| "wan relay actor closed".to_owned())
    }

    /// Initiates an on-demand UBR3/QUIC connection to a paired Personal Space peer by fingerprint.
    pub fn dial_peer(&self, fingerprint: String, manual: bool) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::DialPeer {
                fingerprint,
                manual,
            })
            .map_err(|_| "wan relay actor closed".to_owned())
    }

    /// Runs a TLS + bearer auth + UDP relay connectivity probe against `override_endpoint`
    /// (or the currently configured endpoint if `None`).
    pub fn probe_endpoint(
        &self,
        override_endpoint: Option<RelayControlEndpoint>,
    ) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::ProbeEndpoint { override_endpoint })
            .map_err(|_| "wan relay actor closed".to_owned())
    }

    /// Informs the manager that a peer is actively connected over `path` (suppressing duplicate dials).
    pub fn mark_peer_connected(
        &self,
        fingerprint: String,
        path: ConnectionPath,
    ) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::MarkPeerConnected { fingerprint, path })
            .map_err(|_| "wan relay actor closed".to_owned())
    }

    /// Informs the manager that a previously connected peer disconnected.
    pub fn mark_peer_disconnected(&self, fingerprint: String) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::MarkPeerDisconnected { fingerprint })
            .map_err(|_| "wan relay actor closed".to_owned())
    }

    /// Marks whether a peer currently has an active USP live stream or remote control session so
    /// background Relay -> P2P upgrades are deferred instead of replacing the session mid-stream.
    pub fn set_peer_busy(&self, fingerprint: String, busy: bool) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::SetPeerBusy { fingerprint, busy })
            .map_err(|_| "wan relay actor closed".to_owned())
    }

    /// Notifies that a relayed peer advertised `WAN_P2P_CAP_PROBE` / v4 `WAN_P2P` and is eligible
    /// for P2P upgrade.
    pub fn notify_p2p_ready(
        &self,
        peer_id: DeviceId,
        fingerprint: String,
        relay_udp_addr: SocketAddr,
    ) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::NotifyP2pReady {
                peer_id,
                fingerprint,
                relay_udp_addr,
            })
            .map_err(|_| "wan relay actor closed".to_owned())
    }

    /// Feeds an incoming `WanP2pSignal` received over the authenticated mTLS QUIC control stream.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_p2p_signal(
        &self,
        from: DeviceId,
        fingerprint: String,
        relay_udp_addr: Option<SocketAddr>,
        supports_symmetric_v2: bool,
        peer_observed_ip: Option<IpAddr>,
        symmetric_v2_secret: Option<P2pV2Secret>,
        signal: WanP2pSignal,
    ) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::HandleP2pSignal {
                from,
                fingerprint,
                relay_udp_addr,
                supports_symmetric_v2,
                peer_observed_ip,
                symmetric_v2_secret,
                signal,
            })
            .map_err(|_| "wan relay actor closed".to_owned())
    }

    /// Temporarily pauses or resumes inbound auto-answer and automatic background dialing.
    pub fn set_paused(&self, paused: bool) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::SetPaused(paused))
            .map_err(|_| "wan relay actor closed".to_owned())
    }

    /// Queries the current status, config, and reachable peer list.
    pub async fn snapshot(&self) -> Result<WanRelaySnapshot, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RelayCmd::GetSnapshot { reply: tx })
            .map_err(|_| "wan relay actor closed".to_owned())?;
        rx.await
            .map_err(|_| "wan relay actor closed before snapshot reply".to_owned())
    }

    /// Returns the currently active validated `RelayControlEndpoint`, if enabled and configured.
    pub async fn active_endpoint(&self) -> Result<Option<RelayControlEndpoint>, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RelayCmd::GetActiveEndpoint { reply: tx })
            .map_err(|_| "wan relay actor closed".to_owned())?;
        rx.await
            .map_err(|_| "wan relay actor closed before endpoint reply".to_owned())
    }

    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(RelayCmd::Shutdown);
    }
}

struct WanRelayActor {
    local_device: DeviceInfo,
    identity: NodeIdentity,
    space: PersonalSpace,
    config: WanRelayConfig,
    secret: WanRelaySecret,
    trust_store: TrustStore,
    relay_node: Option<QuicNode>,
    presence_handle: Option<RelayPresenceHandle>,
    presence_gen: u64,
    dial_gen: u64,
    presence_connected: bool,
    paused: bool,
    last_space_rev: u64,
    status: WanRelayStatus,
    online_fps: HashSet<String>,
    connected_paths: HashMap<String, ConnectionPath>,
    wan_peers: HashMap<String, WanPeerReachability>,
    in_flight_dials: HashSet<String>,
    auto_dial_attempts: HashMap<String, RetryBackoff>,
    p2p_ready_peers: HashMap<String, (DeviceId, SocketAddr)>,
    p2p_in_flight: HashSet<String>,
    p2p_pending_offers: HashMap<String, PendingP2pOffer>,
    p2p_attempts: HashMap<String, RetryBackoff>,
    busy_peers: HashSet<String>,
    next_p2p_attempt_id: u64,
    internal_tx: mpsc::UnboundedSender<InternalMsg>,
    internal_rx: Option<mpsc::UnboundedReceiver<InternalMsg>>,
    event_tx: mpsc::UnboundedSender<WanRelayEvent>,
}

impl WanRelayActor {
    fn new(
        local_device: DeviceInfo,
        identity: NodeIdentity,
        space: PersonalSpace,
        config: WanRelayConfig,
        secret: WanRelaySecret,
        event_tx: mpsc::UnboundedSender<WanRelayEvent>,
    ) -> Self {
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        let last_space_rev = space.revision();
        Self {
            local_device,
            identity,
            space,
            config,
            secret,
            trust_store: TrustStore::allow_pairing_tofu(),
            relay_node: None,
            presence_handle: None,
            presence_gen: 0,
            dial_gen: 0,
            presence_connected: false,
            paused: false,
            last_space_rev,
            status: WanRelayStatus::default(),
            online_fps: HashSet::new(),
            connected_paths: HashMap::new(),
            wan_peers: HashMap::new(),
            in_flight_dials: HashSet::new(),
            auto_dial_attempts: HashMap::new(),
            p2p_ready_peers: HashMap::new(),
            p2p_in_flight: HashSet::new(),
            p2p_pending_offers: HashMap::new(),
            p2p_attempts: HashMap::new(),
            busy_peers: HashSet::new(),
            next_p2p_attempt_id: 1,
            internal_tx,
            internal_rx: Some(internal_rx),
            event_tx,
        }
    }

    async fn run(mut self, mut cmd_rx: mpsc::UnboundedReceiver<RelayCmd>) {
        let mut internal_rx = self
            .internal_rx
            .take()
            .expect("internal receiver present at start");
        self.reconcile_presence();

        let mut tick = time::interval(DRIVE_TICK_INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                Some(cmd) = cmd_rx.recv() => {
                    if self.handle_cmd(cmd) {
                        break;
                    }
                }
                Some(msg) = internal_rx.recv() => {
                    self.handle_internal(msg);
                }
                _ = tick.tick() => {
                    self.drive_periodic();
                }
            }
        }

        if let Some(handle) = self.presence_handle.take() {
            handle.stop();
        }
        if let Some(node) = self.relay_node.take() {
            node.close("wan relay shutdown");
        }
    }

    fn build_active_endpoint(&self) -> Option<RelayControlEndpoint> {
        if !self.config.enabled || self.config.mode != "custom" {
            return None;
        }
        build_relay_endpoint(&self.config, &self.secret).ok()
    }

    fn sync_trust_store(&self) {
        let approved: Vec<String> = self
            .space
            .devices()
            .into_iter()
            .filter(|d| !d.paused)
            .map(|d| d.fingerprint.trim().to_ascii_lowercase())
            .filter(|fp| !fp.is_empty())
            .collect();
        self.trust_store.sync_approved_codes(approved);
    }

    fn ensure_relay_node(&mut self) -> Result<QuicNode, String> {
        self.sync_trust_store();
        if let Some(ref node) = self.relay_node {
            return Ok(node.clone());
        }
        let node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            self.local_device.clone(),
            self.identity.clone(),
            self.trust_store.clone(),
            relay_node_quic_config(),
        )
        .map_err(|e| format!("初始化跨网 QUIC 节点失败: {e}"))?;
        self.relay_node = Some(node.clone());
        Ok(node)
    }

    fn emit_status(&self) {
        let _ = self
            .event_tx
            .send(WanRelayEvent::StatusChanged(self.status.clone()));
    }

    fn emit_reachability(&self) {
        let mut list: Vec<WanPeerReachability> = self.wan_peers.values().cloned().collect();
        list.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
        let _ = self
            .event_tx
            .send(WanRelayEvent::ReachabilityChanged(list));
    }

    fn reconcile_presence(&mut self) {
        if let Some(handle) = self.presence_handle.take() {
            handle.stop();
        }
        self.presence_gen = self.presence_gen.saturating_add(1);
        self.dial_gen = self.dial_gen.saturating_add(1);
        self.presence_connected = false;
        self.online_fps.clear();
        self.in_flight_dials.clear();
        self.auto_dial_attempts.clear();
        self.p2p_ready_peers.clear();
        self.p2p_in_flight.clear();
        self.p2p_pending_offers.clear();

        if !self.config.enabled {
            self.status = WanRelayStatus {
                state: WanRelayConnectionState::Disabled,
                tls_rtt_ms: None,
                udp_rtt_ms: None,
                error: None,
                online_peer_count: 0,
            };
            self.wan_peers.clear();
            self.emit_status();
            self.emit_reachability();
            return;
        }

        if self.config.mode == "official" {
            self.status = WanRelayStatus {
                state: WanRelayConnectionState::Unconfigured,
                tls_rtt_ms: None,
                udp_rtt_ms: None,
                error: Some("官方云服务即将开放，请先选择「自建中继节点」".to_owned()),
                online_peer_count: 0,
            };
            self.wan_peers.clear();
            self.emit_status();
            self.emit_reachability();
            return;
        }

        let Some(endpoint) = self.build_active_endpoint() else {
            let reason = if self.config.control_addr.trim().is_empty() {
                "请填写中继控制地址（如 host:44781）"
            } else if !self.config.is_pin_valid() {
                "TLS 证书 SHA-256 指纹需为 64 位十六进制字符"
            } else {
                "请填写账号访问凭据，或粘贴 unbezel-relay:// 链接一键导入"
            };
            self.status = WanRelayStatus {
                state: WanRelayConnectionState::Unconfigured,
                tls_rtt_ms: None,
                udp_rtt_ms: None,
                error: Some(reason.to_owned()),
                online_peer_count: 0,
            };
            self.wan_peers.clear();
            self.emit_status();
            self.emit_reachability();
            return;
        };

        let (handle, mut rx) = RelayPresenceClient::spawn(endpoint, self.identity.fingerprint());
        self.presence_handle = Some(handle);
        let presence_gen = self.presence_gen;
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if tx
                    .send(InternalMsg::Presence {
                        presence_gen,
                        event,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        self.status = WanRelayStatus {
            state: WanRelayConnectionState::Connecting,
            tls_rtt_ms: None,
            udp_rtt_ms: None,
            error: None,
            online_peer_count: 0,
        };
        self.wan_peers.clear();
        self.emit_status();
        self.emit_reachability();
    }

    fn allowed_personal_fps(&self) -> HashSet<String> {
        if self.space.is_blocked() || !self.space.joined() {
            return HashSet::new();
        }
        self.space
            .devices()
            .into_iter()
            .filter(|d| !d.paused)
            .map(|d| d.fingerprint.trim().to_ascii_lowercase())
            .filter(|fp| !fp.is_empty())
            .collect()
    }

    fn recompute_wan_peers(&mut self) {
        let allowed_fps = self.allowed_personal_fps();
        self.in_flight_dials.retain(|fp| allowed_fps.contains(fp));
        self.auto_dial_attempts
            .retain(|fp, _| allowed_fps.contains(fp));

        let mut next: HashMap<String, WanPeerReachability> = HashMap::new();
        let mut online_personal = 0usize;
        for fp in &allowed_fps {
            let is_online = self.online_fps.contains(fp);
            if is_online {
                online_personal += 1;
            }
            if self.in_flight_dials.contains(fp) {
                next.insert(
                    fp.clone(),
                    WanPeerReachability {
                        fingerprint: fp.clone(),
                        status: WanPeerStatus::Connecting,
                        detail: None,
                    },
                );
            } else if is_online {
                if let Some(prev) = self.wan_peers.get(fp)
                    && prev.status == WanPeerStatus::Failed
                {
                    next.insert(fp.clone(), prev.clone());
                } else {
                    next.insert(
                        fp.clone(),
                        WanPeerReachability {
                            fingerprint: fp.clone(),
                            status: WanPeerStatus::Reachable,
                            detail: None,
                        },
                    );
                }
            }
        }
        let peers_changed = next != self.wan_peers;
        let count_changed = self.status.online_peer_count != online_personal;
        self.wan_peers = next;
        self.status.online_peer_count = online_personal;
        if count_changed {
            self.emit_status();
        }
        if peers_changed {
            self.emit_reachability();
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_cmd(&mut self, cmd: RelayCmd) -> bool {
        match cmd {
            RelayCmd::UpdateConfig { mut config, secret } => {
                config.normalize();
                let presence_dirty = config.enabled != self.config.enabled
                    || config.mode != self.config.mode
                    || config.control_addr != self.config.control_addr
                    || config.tls_sha256_pin != self.config.tls_sha256_pin
                    || secret
                        .as_ref()
                        .is_some_and(|s| s.token() != self.secret.token());
                let p2p_reenabled = config.enable_p2p && !self.config.enable_p2p;
                self.config = config;
                if let Some(s) = secret {
                    self.secret = s;
                }
                if p2p_reenabled {
                    self.p2p_attempts.clear();
                }
                if presence_dirty {
                    self.reconcile_presence();
                } else {
                    self.emit_status();
                }
            }
            RelayCmd::SyncPersonalRoster => {
                self.last_space_rev = self.space.revision();
                self.sync_trust_store();
                self.recompute_wan_peers();
            }
            RelayCmd::DialPeer {
                fingerprint,
                manual,
            } => {
                self.start_outbound_dial(&fingerprint, manual);
            }
            RelayCmd::ProbeEndpoint { override_endpoint } => {
                let endpoint = match override_endpoint {
                    Some(ep) => Ok(ep),
                    None => build_relay_endpoint(&self.config, &self.secret),
                };
                match endpoint {
                    Ok(ep) => {
                        let matches_active = self.build_active_endpoint().as_ref() == Some(&ep);
                        let presence_gen = self.presence_gen;
                        let tx = self.internal_tx.clone();
                        let secret_tok = ep.bearer_token.clone();
                        tokio::spawn(async move {
                            let mut report = probe_relay_endpoint(&ep, RELAY_PROBE_TIMEOUT).await;
                            if let Some(ref mut err) = report.error {
                                *err = redact_relay_secret(err, &secret_tok);
                            }
                            let _ = tx.send(InternalMsg::ProbeFinished {
                                presence_gen,
                                matches_active,
                                report,
                            });
                        });
                    }
                    Err(err) => {
                        let report = RelayProbeReport {
                            error: Some(err),
                            ..RelayProbeReport::default()
                        };
                        let _ = self.event_tx.send(WanRelayEvent::ProbeFinished {
                            matches_active: false,
                            report,
                        });
                    }
                }
            }
            RelayCmd::MarkPeerConnected { fingerprint, path } => {
                let fp = fingerprint.trim().to_ascii_lowercase();
                if !fp.is_empty() {
                    let is_relay = path.is_relay();
                    self.connected_paths.insert(fp.clone(), path);
                    if !is_relay {
                        self.p2p_ready_peers.remove(&fp);
                        self.p2p_in_flight.remove(&fp);
                        self.p2p_pending_offers.remove(&fp);
                    }
                }
            }
            RelayCmd::MarkPeerDisconnected { fingerprint } => {
                let fp = fingerprint.trim().to_ascii_lowercase();
                if !fp.is_empty() {
                    self.connected_paths.remove(&fp);
                    self.busy_peers.remove(&fp);
                    self.p2p_ready_peers.remove(&fp);
                    self.p2p_in_flight.remove(&fp);
                    self.p2p_pending_offers.remove(&fp);
                }
            }
            RelayCmd::SetPeerBusy { fingerprint, busy } => {
                let fp = fingerprint.trim().to_ascii_lowercase();
                if !fp.is_empty() {
                    if busy {
                        self.busy_peers.insert(fp);
                    } else {
                        self.busy_peers.remove(&fp);
                    }
                }
            }
            RelayCmd::NotifyP2pReady {
                peer_id,
                fingerprint,
                relay_udp_addr,
            } => {
                let fp = fingerprint.trim().to_ascii_lowercase();
                if fp.len() == 64 {
                    self.p2p_ready_peers
                        .insert(fp.clone(), (peer_id, relay_udp_addr));
                    self.p2p_attempts.remove(&fp);
                }
            }
            RelayCmd::HandleP2pSignal {
                from,
                fingerprint,
                relay_udp_addr,
                supports_symmetric_v2,
                peer_observed_ip,
                symmetric_v2_secret,
                signal,
            } => {
                self.handle_incoming_p2p_signal(
                    from,
                    &fingerprint,
                    relay_udp_addr,
                    supports_symmetric_v2,
                    peer_observed_ip,
                    symmetric_v2_secret,
                    signal,
                );
            }
            RelayCmd::SetPaused(paused) => {
                self.paused = paused;
            }
            RelayCmd::GetSnapshot { reply } => {
                let mut peers: Vec<WanPeerReachability> = self.wan_peers.values().cloned().collect();
                peers.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
                let _ = reply.send(WanRelaySnapshot {
                    config: self.config.clone(),
                    has_token: self.secret.has_token(),
                    status: self.status.clone(),
                    peers,
                });
            }
            RelayCmd::GetActiveEndpoint { reply } => {
                let _ = reply.send(self.build_active_endpoint());
            }
            RelayCmd::Shutdown => return true,
        }
        false
    }

    #[allow(clippy::too_many_lines)]
    fn handle_internal(&mut self, msg: InternalMsg) {
        match msg {
            InternalMsg::Presence {
                presence_gen,
                event,
            } => {
                if presence_gen != self.presence_gen {
                    return;
                }
                self.handle_presence_event(event);
            }
            InternalMsg::DialFinished {
                dial_gen,
                fp,
                manual,
                result,
            } => {
                if dial_gen != self.dial_gen {
                    if let Ok(session) = result {
                        session.close("stale wan relay dial");
                    }
                    return;
                }
                self.in_flight_dials.remove(&fp);
                match result {
                    Ok(session) => {
                        self.auto_dial_attempts.remove(&fp);
                        self.connected_paths
                            .insert(fp.clone(), session.connection_path());
                        if let Some(entry) = self.wan_peers.get_mut(&fp) {
                            entry.status = WanPeerStatus::Reachable;
                            entry.detail = None;
                        }
                        self.emit_reachability();
                        let _ = self.event_tx.send(WanRelayEvent::SessionEstablished {
                            fingerprint: fp,
                            session: Box::new(session),
                            via_p2p: false,
                            manual,
                        });
                    }
                    Err(err) => {
                        let safe = redact_relay_secret(&err, self.secret.token());
                        let friendly = format_relay_error(&safe);
                        let retry = self
                            .auto_dial_attempts
                            .entry(fp.clone())
                            .or_insert(RetryBackoff {
                                next: None,
                                failures: 0,
                            });
                        let delay = (2_u64 << retry.failures.min(4)).min(30);
                        retry.failures = retry.failures.saturating_add(1);
                        retry.next = Some(Instant::now() + Duration::from_secs(delay));
                        self.wan_peers.insert(
                            fp.clone(),
                            WanPeerReachability {
                                fingerprint: fp.clone(),
                                status: WanPeerStatus::Failed,
                                detail: Some(friendly.clone()),
                            },
                        );
                        self.emit_reachability();
                        let _ = self.event_tx.send(WanRelayEvent::DialFailed {
                            fingerprint: fp,
                            manual,
                            error: friendly,
                        });
                    }
                }
            }
            InternalMsg::ProbeFinished {
                presence_gen,
                matches_active,
                report,
            } => {
                let affects_live = self.config.enabled
                    && matches_active
                    && presence_gen == self.presence_gen;
                if affects_live {
                    apply_probe_to_status(&mut self.status, self.presence_connected, &report);
                    self.emit_status();
                }
                let _ = self.event_tx.send(WanRelayEvent::ProbeFinished {
                    matches_active,
                    report,
                });
            }
            InternalMsg::P2pOfferReady {
                dial_gen,
                fp,
                peer_id,
                attempt_id,
                stun_addr,
                duration_ms,
                result,
            } => {
                if dial_gen != self.dial_gen {
                    return;
                }
                let bundle = match result {
                    Ok(bundle) => *bundle,
                    Err(err) => {
                        self.p2p_in_flight.remove(&fp);
                        self.record_p2p_failure(&fp, Instant::now());
                        let _ = self.event_tx.send(WanRelayEvent::P2pAttemptRecorded(Box::new(
                            P2pAttemptRecord {
                                peer_id: peer_id.as_str().to_owned(),
                                role: "initiator".to_owned(),
                                attempt_id,
                                outcome: P2pAttemptOutcome::Failed,
                                duration_ms,
                                detail: Some(err.clone()),
                                ..P2pAttemptRecord::default()
                            },
                        )));
                        let _ = self.event_tx.send(WanRelayEvent::P2pUpgradeFailed {
                            peer_id,
                            fingerprint: fp,
                            error: err,
                        });
                        return;
                    }
                };
                let still_relayed = self
                    .connected_paths
                    .get(&fp)
                    .is_some_and(ConnectionPath::is_relay);
                if !still_relayed
                    || !self.config.enabled
                    || !self.config.enable_p2p
                    || self.busy_peers.contains(&fp)
                {
                    self.p2p_in_flight.remove(&fp);
                    return;
                }
                let candidates = bundle.wire_candidates();
                let punch_token = bundle.punch_token;
                self.p2p_pending_offers.insert(
                    fp,
                    PendingP2pOffer {
                        attempt_id,
                        peer_id: peer_id.clone(),
                        bundle,
                        created_at: Instant::now(),
                    },
                );
                let _ = self.event_tx.send(WanRelayEvent::P2pSignalOutbound {
                    peer_id,
                    signal: WanP2pSignal::Offer {
                        attempt_id,
                        stun_addr,
                        candidates,
                        punch_token,
                    },
                });
            }
            InternalMsg::P2pUpgradeFinished {
                dial_gen,
                fp,
                peer_id,
                mut record,
                result,
            } => {
                if dial_gen != self.dial_gen {
                    if let Ok(session) = result {
                        session.close("stale p2p upgrade");
                    }
                    return;
                }
                self.p2p_in_flight.remove(&fp);
                self.p2p_pending_offers.remove(&fp);
                match result {
                    Ok(session) => {
                        if self.busy_peers.contains(&fp) {
                            // Never interrupt an active USP stream or remote control session mid-flight;
                            // keep `p2p_ready_peers` intact so upgrade resumes once peer becomes idle.
                            record.outcome = P2pAttemptOutcome::Deferred;
                            record.detail =
                                Some("deferred p2p upgrade while peer is busy".to_owned());
                            let _ = self
                                .event_tx
                                .send(WanRelayEvent::P2pAttemptRecorded(record));
                            session.close("deferred p2p upgrade while peer is busy");
                            return;
                        }
                        self.p2p_attempts.remove(&fp);
                        self.p2p_ready_peers.remove(&fp);
                        self.connected_paths
                            .insert(fp.clone(), session.connection_path());
                        let _ = self
                            .event_tx
                            .send(WanRelayEvent::P2pAttemptRecorded(record));
                        let _ = self.event_tx.send(WanRelayEvent::SessionEstablished {
                            fingerprint: fp,
                            session: Box::new(session),
                            via_p2p: true,
                            manual: false,
                        });
                    }
                    Err(err) => {
                        self.record_p2p_failure(&fp, Instant::now());
                        let _ = self
                            .event_tx
                            .send(WanRelayEvent::P2pAttemptRecorded(record));
                        let _ = self.event_tx.send(WanRelayEvent::P2pUpgradeFailed {
                            peer_id,
                            fingerprint: fp,
                            error: err,
                        });
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_presence_event(&mut self, event: RelayPresenceEvent) {
        match event {
            RelayPresenceEvent::Connected { tls_rtt } => {
                self.presence_connected = true;
                self.status.state = WanRelayConnectionState::Ready;
                self.status.tls_rtt_ms = Some(tls_rtt.as_secs_f64() * 1000.0);
                self.status.error = None;
                self.emit_status();
            }
            RelayPresenceEvent::OnlinePeers(fps) => {
                let local_hex = self.identity.fingerprint().full_hex();
                self.online_fps = fps
                    .into_iter()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| s.len() == 64 && !s.eq_ignore_ascii_case(&local_hex))
                    .collect();
                self.recompute_wan_peers();
            }
            RelayPresenceEvent::IncomingRendezvous {
                peer_fp,
                purpose,
                lease,
            } => {
                if purpose != "control" || !self.config.enabled || self.paused {
                    return;
                }
                let fp = peer_fp.trim().to_ascii_lowercase();
                if !self.allowed_personal_fps().contains(&fp) {
                    return;
                }
                if self
                    .connected_paths
                    .get(&fp)
                    .is_some_and(|p| *p == ConnectionPath::DirectLan)
                    || self.in_flight_dials.contains(&fp)
                {
                    return;
                }
                let Some(expected_fp) = PeerFingerprint::from_hex(&fp) else {
                    return;
                };
                let Ok(node) = self.ensure_relay_node() else {
                    return;
                };
                self.in_flight_dials.insert(fp.clone());
                self.wan_peers.insert(
                    fp.clone(),
                    WanPeerReachability {
                        fingerprint: fp.clone(),
                        status: WanPeerStatus::Connecting,
                        detail: None,
                    },
                );
                self.emit_reachability();

                let space = self.space.clone();
                let device = self.local_device.clone();
                let tx = self.internal_tx.clone();
                let dial_gen = self.dial_gen;
                let secret_tok = self.secret.token().to_owned();
                tokio::spawn(async move {
                    let result = async {
                        let (session, _info) = node
                            .resume_via_relay_lease(&lease, expected_fp, RELAY_DIAL_TIMEOUT)
                            .await
                            .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                        if session.remote_device().id == device.id {
                            session.close("duplicate device name");
                            return Err("两台设备同名，请先修改其中一台的设备名".to_owned());
                        }
                        space.admit(&session, &device).await?;
                        Ok(session)
                    }
                    .await;
                    let _ = tx.send(InternalMsg::DialFinished {
                        dial_gen,
                        fp,
                        manual: false,
                        result,
                    });
                });
            }
            RelayPresenceEvent::Disconnected(reason) => {
                let safe = redact_relay_secret(&reason, self.secret.token());
                let lower = safe.to_ascii_lowercase();
                let (state, friendly) = if lower.contains("401")
                    || lower.contains("403")
                    || lower.contains("unauthorized")
                    || lower.contains("forbidden")
                {
                    (
                        WanRelayConnectionState::AuthFailed,
                        "账号认证失败（HTTP 401/403），请检查访问凭据".to_owned(),
                    )
                } else if lower.contains("udp") {
                    (
                        WanRelayConnectionState::UdpBlocked,
                        format!("UDP 路径受阻：{safe}"),
                    )
                } else if lower.contains("badsignature")
                    || lower.contains("certificate")
                    || lower.contains("pin")
                {
                    (
                        WanRelayConnectionState::Error,
                        "TLS 证书指纹校验未通过，请核对 64 位 SHA-256 指纹".to_owned(),
                    )
                } else {
                    (
                        WanRelayConnectionState::Error,
                        format!("与中继节点断开，正在重连…（{safe}）"),
                    )
                };
                self.presence_connected = false;
                self.status.state = state;
                self.status.tls_rtt_ms = None;
                self.status.error = Some(friendly);
                self.online_fps.clear();
                self.recompute_wan_peers();
                self.emit_status();
            }
        }
    }

    fn start_outbound_dial(&mut self, fingerprint: &str, manual: bool) {
        let fp = fingerprint.trim().to_ascii_lowercase();
        if fp.is_empty() {
            return;
        }
        if !self.allowed_personal_fps().contains(&fp) {
            if manual {
                let _ = self.event_tx.send(WanRelayEvent::DialFailed {
                    fingerprint: fp,
                    manual: true,
                    error: "该设备未在有效个人空间名册中或已暂停".to_owned(),
                });
            }
            return;
        }
        if self.connected_paths.contains_key(&fp) || self.in_flight_dials.contains(&fp) {
            return;
        }
        let Some(endpoint) = self.build_active_endpoint() else {
            if manual {
                let _ = self.event_tx.send(WanRelayEvent::DialFailed {
                    fingerprint: fp,
                    manual: true,
                    error: "跨网连接未就绪，请先完成中继节点配置并开启服务".to_owned(),
                });
            }
            return;
        };
        let Some(expected_fp) = PeerFingerprint::from_hex(&fp) else {
            if manual {
                let _ = self.event_tx.send(WanRelayEvent::DialFailed {
                    fingerprint: fp,
                    manual: true,
                    error: "无法识别目标设备指纹".to_owned(),
                });
            }
            return;
        };
        let node = match self.ensure_relay_node() {
            Ok(n) => n,
            Err(err) => {
                if manual {
                    let _ = self.event_tx.send(WanRelayEvent::DialFailed {
                        fingerprint: fp,
                        manual: true,
                        error: err,
                    });
                }
                return;
            }
        };

        self.in_flight_dials.insert(fp.clone());
        self.wan_peers.insert(
            fp.clone(),
            WanPeerReachability {
                fingerprint: fp.clone(),
                status: WanPeerStatus::Connecting,
                detail: None,
            },
        );
        self.emit_reachability();

        let space = self.space.clone();
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let dial_gen = self.dial_gen;
        let secret_tok = self.secret.token().to_owned();
        let replace = manual;
        tokio::spawn(async move {
            let result = async {
                let (session, _info) = node
                    .resume_via_public_relay(
                        &endpoint,
                        expected_fp,
                        Some(RELAY_LEASE_TTL_SECS),
                        replace,
                        RELAY_DIAL_TIMEOUT,
                    )
                    .await
                    .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                if session.remote_device().id == device.id {
                    session.close("duplicate device name");
                    return Err("两台设备同名，请先修改其中一台的设备名".to_owned());
                }
                space.admit(&session, &device).await?;
                Ok(session)
            }
            .await;
            let _ = tx.send(InternalMsg::DialFinished {
                dial_gen,
                fp,
                manual,
                result,
            });
        });
    }

    fn drive_periodic(&mut self) {
        let rev = self.space.revision();
        if rev != self.last_space_rev {
            self.last_space_rev = rev;
            self.sync_trust_store();
            self.recompute_wan_peers();
        }
        if self.paused || !self.config.enabled || self.space.is_blocked() || !self.space.joined() {
            return;
        }
        let now = Instant::now();

        // 1. Background auto-dial when `on_demand_only == false`.
        if !self.config.on_demand_only && self.build_active_endpoint().is_some() {
            let candidates: Vec<String> = self
                .allowed_personal_fps()
                .into_iter()
                .filter(|fp| {
                    self.online_fps.contains(fp)
                        && !self.connected_paths.contains_key(fp)
                        && !self.in_flight_dials.contains(fp)
                        && self
                            .auto_dial_attempts
                            .get(fp)
                            .is_none_or(|r| r.next.is_some_and(|next| next <= now))
                })
                .collect();
            for fp in candidates {
                self.start_outbound_dial(&fp, false);
            }
        }

        // 2. Expire stale pending P2P offers and initiate deterministic P2P upgrades.
        let expired: Vec<String> = self
            .p2p_pending_offers
            .iter()
            .filter(|(_, o)| now.saturating_duration_since(o.created_at) > P2P_PENDING_OFFER_TTL)
            .map(|(fp, _)| fp.clone())
            .collect();
        for fp in expired {
            if let Some(offer) = self.p2p_pending_offers.remove(&fp) {
                let mut rec = P2pAttemptRecord {
                    peer_id: offer.peer_id.as_str().to_owned(),
                    role: "initiator".to_owned(),
                    attempt_id: offer.attempt_id,
                    outcome: P2pAttemptOutcome::Expired,
                    duration_ms: u64::try_from(now.saturating_duration_since(offer.created_at).as_millis())
                        .unwrap_or(u64::MAX),
                    detail: Some("offer timed out waiting for Answer".to_owned()),
                    ..P2pAttemptRecord::default()
                };
                rec.apply_bundle_telemetry(&offer.bundle.telemetry_summary());
                let _ = self
                    .event_tx
                    .send(WanRelayEvent::P2pAttemptRecorded(Box::new(rec)));
            }
            self.p2p_in_flight.remove(&fp);
            self.record_p2p_failure(&fp, now);
        }

        if self.config.enable_p2p {
            let local_fp = self.identity.fingerprint();
            let targets: Vec<(DeviceId, String, SocketAddr)> = self
                .p2p_ready_peers
                .iter()
                .filter_map(|(fp, (peer_id, relay_udp_addr))| {
                    if !self
                        .connected_paths
                        .get(fp)
                        .is_some_and(ConnectionPath::is_relay)
                        || self.p2p_in_flight.contains(fp)
                        || self.busy_peers.contains(fp)
                    {
                        return None;
                    }
                    let remote_fp = PeerFingerprint::from_hex(fp)?;
                    if local_fp.0 >= remote_fp.0 {
                        return None;
                    }
                    if let Some(retry) = self.p2p_attempts.get(fp)
                        && (retry.failures >= P2P_MAX_AUTO_FAILURES
                            || retry.next.is_none_or(|next| next > now))
                    {
                        return None;
                    }
                    Some((peer_id.clone(), fp.clone(), *relay_udp_addr))
                })
                .collect();
            for (peer_id, fp, relay_udp_addr) in targets {
                self.start_p2p_offer(peer_id, fp, relay_udp_addr);
            }
        }
    }

    fn record_p2p_failure(&mut self, fp: &str, now: Instant) {
        let entry = self
            .p2p_attempts
            .entry(fp.to_owned())
            .or_insert(RetryBackoff {
                next: None,
                failures: 0,
            });
        let delay = match entry.failures {
            0 => 45,
            1 => 120,
            _ => 300,
        };
        entry.failures = entry.failures.saturating_add(1);
        entry.next = Some(now + Duration::from_secs(delay));
    }

    fn start_p2p_offer(&mut self, peer_id: DeviceId, fp: String, relay_udp_addr: SocketAddr) {
        let attempt_id = self.next_p2p_attempt_id;
        self.next_p2p_attempt_id = self.next_p2p_attempt_id.wrapping_add(1).max(1);
        self.p2p_in_flight.insert(fp.clone());
        let tx = self.internal_tx.clone();
        let dial_gen = self.dial_gen;
        let secret_tok = self.secret.token().to_owned();
        tokio::spawn(async move {
            let started = Instant::now();
            let result = async {
                let punch_token = generate_p2p_punch_token().map_err(|e| e.to_string())?;
                let opts = P2pDiscoveryOptions {
                    stun_timeout: P2P_STUN_TIMEOUT,
                    ..P2pDiscoveryOptions::default()
                };
                let bundle = P2pPathBundle::prepare(relay_udp_addr, punch_token, &opts)
                    .await
                    .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                Ok::<_, String>(Box::new(bundle))
            }
            .await;
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let _ = tx.send(InternalMsg::P2pOfferReady {
                dial_gen,
                fp,
                peer_id,
                attempt_id,
                stun_addr: relay_udp_addr,
                duration_ms,
                result,
            });
        });
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn handle_incoming_p2p_signal(
        &mut self,
        from: DeviceId,
        fingerprint: &str,
        relay_udp_addr: Option<SocketAddr>,
        supports_symmetric_v2: bool,
        peer_observed_ip: Option<IpAddr>,
        symmetric_v2_secret: Option<P2pV2Secret>,
        signal: WanP2pSignal,
    ) {
        let fp = fingerprint.trim().to_ascii_lowercase();
        if fp.len() != 64
            || !self.allowed_personal_fps().contains(&fp)
            || !self.config.enabled
            || !self.config.enable_p2p
            || self.paused
        {
            if let WanP2pSignal::Offer { attempt_id, .. } = signal {
                let _ = self.event_tx.send(WanRelayEvent::P2pSignalOutbound {
                    peer_id: from,
                    signal: WanP2pSignal::Reject {
                        attempt_id,
                        reason: "P2P disabled or peer not permitted".to_owned(),
                    },
                });
            }
            return;
        }
        // Use ONLY the authoritative live signaling session's capability, relay-attested peer IP,
        // and TLS-1.3-exporter-derived Phase-2 secret — never backfill from cached readiness maps.
        let Some(expected_fp) = PeerFingerprint::from_hex(&fp) else {
            return;
        };

        match signal {
            WanP2pSignal::Offer {
                attempt_id,
                stun_addr,
                candidates,
                punch_token,
            } => {
                let Some(own_relay_udp) = relay_udp_addr else {
                    return;
                };
                if expected_fp.0 >= self.identity.fingerprint().0 {
                    return;
                }
                if self.p2p_in_flight.contains(&fp) || self.busy_peers.contains(&fp) {
                    let _ = self.event_tx.send(WanRelayEvent::P2pSignalOutbound {
                        peer_id: from,
                        signal: WanP2pSignal::Reject {
                            attempt_id,
                            reason: "peer busy".to_owned(),
                        },
                    });
                    return;
                }
                let effective_stun = if stun_addr.ip() == own_relay_udp.ip() {
                    stun_addr
                } else {
                    own_relay_udp
                };
                let Ok(node) = self.ensure_relay_node() else {
                    return;
                };
                self.p2p_in_flight.insert(fp.clone());
                let space = self.space.clone();
                let local_device = self.local_device.clone();
                let tx = self.internal_tx.clone();
                let event_tx = self.event_tx.clone();
                let dial_gen = self.dial_gen;
                let secret_tok = self.secret.token().to_owned();
                let verified_peer_ipv4 = peer_observed_ip.and_then(|ip| match ip {
                    IpAddr::V4(v4) => Some(v4),
                    IpAddr::V6(_) => None,
                });
                tokio::spawn(async move {
                    let started = Instant::now();
                    let remote_v6 = candidates.iter().filter(|a| a.is_ipv6()).count();
                    let remote_v4 = candidates.len().saturating_sub(remote_v6);
                    let mut record = P2pAttemptRecord {
                        peer_id: from.as_str().to_owned(),
                        role: "responder".to_owned(),
                        attempt_id,
                        outcome: P2pAttemptOutcome::Failed,
                        remote_v6_candidates: remote_v6,
                        remote_v4_candidates: remote_v4,
                        peer_supports_symmetric_v2: supports_symmetric_v2,
                        has_verified_peer_ipv4: verified_peer_ipv4.is_some(),
                        has_symmetric_v2_secret: symmetric_v2_secret.is_some(),
                        ..P2pAttemptRecord::default()
                    };
                    let result = async {
                        let disc_opts = P2pDiscoveryOptions {
                            stun_timeout: P2P_STUN_TIMEOUT,
                            ..P2pDiscoveryOptions::default()
                        };
                        let bundle = P2pPathBundle::prepare(effective_stun, punch_token, &disc_opts)
                            .await
                            .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                        record.apply_bundle_telemetry(&bundle.telemetry_summary());
                        let local_candidates = bundle.wire_candidates();
                        let _ = event_tx.send(WanRelayEvent::P2pSignalOutbound {
                            peer_id: from.clone(),
                            signal: WanP2pSignal::Answer {
                                attempt_id,
                                candidates: local_candidates,
                            },
                        });
                        let punch_opts = P2pPunchOptions {
                            overall_timeout: P2P_PUNCH_TIMEOUT,
                            attempt_id,
                            peer_supports_symmetric_v2: supports_symmetric_v2,
                            verified_peer_ipv4,
                            symmetric_v2_secret,
                            ..P2pPunchOptions::default()
                        };
                        record.symmetric_v2_eligible =
                            bundle.is_symmetric_v2_eligible(&candidates, &punch_opts);
                        let (session, strategy, path_kind) = node
                            .establish_direct_p2p(
                                bundle,
                                &candidates,
                                PunchRole::Responder,
                                expected_fp,
                                &punch_opts,
                                P2P_HANDSHAKE_TIMEOUT,
                            )
                            .await
                            .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                        if session.remote_device().id == local_device.id {
                            session.close("duplicate device name");
                            return Err("两台设备同名".to_owned());
                        }
                        space.admit(&session, &local_device).await?;
                        record.strategy = Some(strategy);
                        record.path_kind = Some(path_kind);
                        record.established_rtt_ms = Some(session.rtt().as_secs_f64() * 1000.0);
                        Ok(session)
                    }
                    .await;
                    record.duration_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    match &result {
                        Ok(_) => {
                            record.outcome = P2pAttemptOutcome::Succeeded;
                        }
                        Err(err) => {
                            record.outcome = P2pAttemptOutcome::Failed;
                            record.detail = Some(err.clone());
                        }
                    }
                    let _ = tx.send(InternalMsg::P2pUpgradeFinished {
                        dial_gen,
                        fp,
                        peer_id: from,
                        record: Box::new(record),
                        result,
                    });
                });
            }
            WanP2pSignal::Answer {
                attempt_id,
                candidates,
            } => {
                let Some(offer) = self.p2p_pending_offers.remove(&fp) else {
                    return;
                };
                if offer.attempt_id != attempt_id || offer.peer_id != from {
                    self.p2p_in_flight.remove(&fp);
                    return;
                }
                let Ok(node) = self.ensure_relay_node() else {
                    self.p2p_in_flight.remove(&fp);
                    return;
                };
                let space = self.space.clone();
                let local_device = self.local_device.clone();
                let tx = self.internal_tx.clone();
                let dial_gen = self.dial_gen;
                let secret_tok = self.secret.token().to_owned();
                let verified_peer_ipv4 = peer_observed_ip.and_then(|ip| match ip {
                    IpAddr::V4(v4) => Some(v4),
                    IpAddr::V6(_) => None,
                });
                tokio::spawn(async move {
                    let started = offer.created_at;
                    let remote_v6 = candidates.iter().filter(|a| a.is_ipv6()).count();
                    let remote_v4 = candidates.len().saturating_sub(remote_v6);
                    let mut record = P2pAttemptRecord {
                        peer_id: from.as_str().to_owned(),
                        role: "initiator".to_owned(),
                        attempt_id,
                        outcome: P2pAttemptOutcome::Failed,
                        remote_v6_candidates: remote_v6,
                        remote_v4_candidates: remote_v4,
                        peer_supports_symmetric_v2: supports_symmetric_v2,
                        has_verified_peer_ipv4: verified_peer_ipv4.is_some(),
                        has_symmetric_v2_secret: symmetric_v2_secret.is_some(),
                        ..P2pAttemptRecord::default()
                    };
                    record.apply_bundle_telemetry(&offer.bundle.telemetry_summary());
                    let result = async {
                        let punch_opts = P2pPunchOptions {
                            overall_timeout: P2P_PUNCH_TIMEOUT,
                            attempt_id,
                            peer_supports_symmetric_v2: supports_symmetric_v2,
                            verified_peer_ipv4,
                            symmetric_v2_secret,
                            ..P2pPunchOptions::default()
                        };
                        record.symmetric_v2_eligible =
                            offer.bundle.is_symmetric_v2_eligible(&candidates, &punch_opts);
                        let (session, strategy, path_kind) = node
                            .establish_direct_p2p(
                                offer.bundle,
                                &candidates,
                                PunchRole::Initiator,
                                expected_fp,
                                &punch_opts,
                                P2P_HANDSHAKE_TIMEOUT,
                            )
                            .await
                            .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                        if session.remote_device().id == local_device.id {
                            session.close("duplicate device name");
                            return Err("两台设备同名".to_owned());
                        }
                        space.admit(&session, &local_device).await?;
                        record.strategy = Some(strategy);
                        record.path_kind = Some(path_kind);
                        record.established_rtt_ms = Some(session.rtt().as_secs_f64() * 1000.0);
                        Ok(session)
                    }
                    .await;
                    record.duration_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    match &result {
                        Ok(_) => {
                            record.outcome = P2pAttemptOutcome::Succeeded;
                        }
                        Err(err) => {
                            record.outcome = P2pAttemptOutcome::Failed;
                            record.detail = Some(err.clone());
                        }
                    }
                    let _ = tx.send(InternalMsg::P2pUpgradeFinished {
                        dial_gen,
                        fp,
                        peer_id: from,
                        record: Box::new(record),
                        result,
                    });
                });
            }
            WanP2pSignal::Reject { attempt_id, reason } => {
                if self
                    .p2p_pending_offers
                    .get(&fp)
                    .is_some_and(|o| o.attempt_id == attempt_id)
                {
                    let offer = self.p2p_pending_offers.remove(&fp);
                    self.p2p_in_flight.remove(&fp);
                    let mut rec = P2pAttemptRecord {
                        peer_id: from.as_str().to_owned(),
                        role: "initiator".to_owned(),
                        attempt_id,
                        outcome: P2pAttemptOutcome::Rejected,
                        duration_ms: offer.as_ref().map_or(0, |o| {
                            u64::try_from(o.created_at.elapsed().as_millis()).unwrap_or(u64::MAX)
                        }),
                        detail: Some(reason.clone()),
                        ..P2pAttemptRecord::default()
                    };
                    if let Some(ref o) = offer {
                        rec.apply_bundle_telemetry(&o.bundle.telemetry_summary());
                    }
                    let _ = self
                        .event_tx
                        .send(WanRelayEvent::P2pAttemptRecorded(Box::new(rec)));
                    if reason.eq_ignore_ascii_case("peer busy") {
                        // Remote peer is actively streaming/controlled: defer briefly without
                        // burning the permanent NAT auto-failure retry budget.
                        let entry = self.p2p_attempts.entry(fp.clone()).or_insert(RetryBackoff {
                            next: None,
                            failures: 0,
                        });
                        entry.next = Some(Instant::now() + Duration::from_secs(5));
                    } else {
                        self.record_p2p_failure(&fp, Instant::now());
                    }
                    let _ = self.event_tx.send(WanRelayEvent::P2pUpgradeFailed {
                        peer_id: from,
                        fingerprint: fp,
                        error: reason,
                    });
                }
            }
        }
    }
}

fn apply_probe_to_status(
    status: &mut WanRelayStatus,
    presence_connected: bool,
    report: &RelayProbeReport,
) {
    status.udp_rtt_ms = report.udp_ok.then_some(report.udp_rtt_ms).flatten();
    if report.tls_ok && report.auth_ok && report.udp_ok {
        if presence_connected {
            status.state = WanRelayConnectionState::Ready;
            status.error = None;
        } else if matches!(
            status.state,
            WanRelayConnectionState::UdpBlocked | WanRelayConnectionState::AuthFailed
        ) {
            status.state = WanRelayConnectionState::Connecting;
            status.error = None;
        }
    } else if report.tls_ok && !report.auth_ok {
        status.state = WanRelayConnectionState::AuthFailed;
        status.error = Some("账号认证失败，请核对访问凭据".to_owned());
    } else if report.tls_ok && report.auth_ok && !report.udp_ok {
        status.state = WanRelayConnectionState::UdpBlocked;
        status.error = Some("控制面正常，但 UDP 转发探测失败".to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::{DeviceCapabilities, DeviceRole, DisplaySpec, Platform};

    fn test_device(name: &str) -> DeviceInfo {
        DeviceInfo::new(
            DeviceId::new(name),
            name,
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1728, 1117, 14.2, 2.0),
            DeviceCapabilities::desktop_full(),
        )
    }

    #[test]
    fn wan_relay_secret_persists_atomically_with_0600_and_redacts_debug() {
        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("relay-secret.json");
        let secret = WanRelaySecret::new("super-secret-relay-token-42").unwrap();
        let dbg = format!("{secret:?}");
        assert!(
            !dbg.contains("super-secret-relay-token-42"),
            "Debug must redact token: {dbg}"
        );
        assert!(dbg.contains("REDACTED"));

        secret.save_to_path(&secret_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&secret_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "relay-secret.json must be mode 0600 on Unix");
        }
        let reloaded = WanRelaySecret::load_from_path(&secret_path).unwrap();
        assert_eq!(reloaded.token(), "super-secret-relay-token-42");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn wan_relay_p2p_upgrade_defers_while_peer_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let local_id = NodeIdentity::generate("relay-local").unwrap();
        let peer_id = NodeIdentity::generate("relay-peer").unwrap();

        // Ensure remote fingerprint < local fingerprint so incoming Offer passes tie-break.
        let (local_identity, remote_identity) = if peer_id.fingerprint().0 < local_id.fingerprint().0
        {
            (local_id, peer_id)
        } else {
            (peer_id, local_id)
        };
        let remote_fp = remote_identity.fingerprint().full_hex();

        let local_dev = test_device("relay-local");
        let remote_dev = test_device("relay-peer");
        let space =
            PersonalSpace::open(dir.path().join("roster.json"), local_identity.clone()).unwrap();
        let remote_dir = tempfile::tempdir().unwrap();
        let remote_space = PersonalSpace::open(
            remote_dir.path().join("roster.json"),
            remote_identity.clone(),
        )
        .unwrap();

        let local_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            local_dev.clone(),
            local_identity.clone(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::app_listener(),
        )
        .unwrap();
        let remote_node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            remote_dev.clone(),
            remote_identity.clone(),
            TrustStore::allow_pairing_tofu(),
            QuicConfig::app_listener(),
        )
        .unwrap();
        let (rs, ls) = tokio::join!(
            remote_node.connect_personal(
                local_node.local_addr().unwrap(),
                unbezel_transport::PersonalLink::Pair,
            ),
            local_node.accept()
        );
        let rs = rs.unwrap();
        let ls = ls.unwrap().unwrap();
        let (adm_l, adm_r) = tokio::join!(
            space.admit(&ls, &local_dev),
            remote_space.admit(&rs, &remote_dev)
        );
        adm_l.unwrap();
        adm_r.unwrap();
        rs.close("paired");
        ls.close("paired");
        local_node.close("paired");
        remote_node.close("paired");

        let config = WanRelayConfig {
            enabled: true,
            mode: "custom".to_owned(),
            control_addr: "127.0.0.1:44781".to_owned(),
            tls_sha256_pin: "a".repeat(64),
            enable_p2p: true,
            ..WanRelayConfig::default()
        };
        let secret = WanRelaySecret::new("tok-busy-guard").unwrap();
        let mut handle = WanRelayClient::spawn(local_dev, local_identity, space, config, secret);

        let relay_udp: SocketAddr = "127.0.0.1:44782".parse().unwrap();
        handle
            .client
            .mark_peer_connected(
                remote_fp.clone(),
                ConnectionPath::Relay {
                    udp_addr: relay_udp,
                    circuit_id: 7,
                },
            )
            .unwrap();
        handle
            .client
            .set_peer_busy(remote_fp.clone(), true)
            .unwrap();
        handle
            .client
            .handle_p2p_signal(
                DeviceId::new("relay-peer"),
                remote_fp.clone(),
                Some(relay_udp),
                true,
                None,
                None,
                WanP2pSignal::Offer {
                    attempt_id: 99,
                    stun_addr: relay_udp,
                    candidates: vec!["127.0.0.1:50000".parse().unwrap()],
                    punch_token: [0x11; 16],
                },
            )
            .unwrap();

        let mut saw_busy_reject = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(WanRelayEvent::P2pSignalOutbound {
                peer_id,
                signal: WanP2pSignal::Reject { attempt_id, reason },
            })) = tokio::time::timeout(Duration::from_millis(200), handle.events.recv()).await
                && peer_id == DeviceId::new("relay-peer")
                && attempt_id == 99
                && reason == "peer busy"
            {
                saw_busy_reject = true;
                break;
            }
        }
        assert!(
            saw_busy_reject,
            "busy peer must reject incoming P2P Offer with `peer busy` instead of interrupting active stream"
        );

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn wan_relay_reconcile_presence_clears_p2p_ready_peers() {
        let dir = tempfile::tempdir().unwrap();
        let identity = NodeIdentity::generate("relay-reconcile").unwrap();
        let space =
            PersonalSpace::open(dir.path().join("roster.json"), identity.clone()).unwrap();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let mut actor = WanRelayActor::new(
            test_device("relay-reconcile"),
            identity,
            space,
            WanRelayConfig {
                enabled: false,
                ..WanRelayConfig::default()
            },
            WanRelaySecret::default(),
            event_tx,
        );
        let peer_fp = "a".repeat(64);
        actor.p2p_ready_peers.insert(
            peer_fp.clone(),
            (
                DeviceId::new("old-peer"),
                "127.0.0.1:44782".parse().unwrap(),
            ),
        );
        actor.p2p_in_flight.insert(peer_fp);

        actor.reconcile_presence();

        assert!(
            actor.p2p_ready_peers.is_empty(),
            "reconcile_presence must clear cached p2p_ready_peers on presence/config reset"
        );
        assert!(actor.p2p_in_flight.is_empty());
        assert!(actor.p2p_pending_offers.is_empty());
    }
}
