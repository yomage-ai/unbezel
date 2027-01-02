//! Reusable cross-WAN relay presence, on-demand UBR3/QUIC dialer, inbound auto-answer,
//! P2P NAT hole-punching upgrade, connectivity probing, and `unbezel-relay://` URI helper.
//!
//! Designed to be shared directly by desktop (`unbezel-app`) and mobile (`mobile_space.rs`)
//! without duplicating TLS pin + bearer token auth, presence heartbeat handling, reachability
//! filtering, or QUIC/P2P session admission.
//!
//! Security invariants:
//! - Only already-paired, non-paused [`PersonalSpace`] members can appear in reachability,
//!   dial out via `PersonalLink::Resume`, auto-answer `"control"` rendezvous, or negotiate P2P
//!   hole-punching.
//! - Same-account unpaired peers that explicitly advertise `discoverable: true` may appear in
//!   [`WanDiscoveredPeer`] and initiate or receive rate-limited `"pair"` rendezvous using per-session
//!   pinned `PersonalLink::Pair`; inbound `"pair"` handshakes NEVER auto-admit into
//!   [`PersonalSpace`] and always require explicit local user confirmation.
//! - [`WanRelaySecret`] never prints raw bearer tokens in `Debug`, snapshots, or error strings,
//!   and persists via `storage::write_atomic_with` (mode `0600` on Unix).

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
use unbezel_proto::{APP_VERSION, DeviceId, DeviceInfo, PROTOCOL_VERSION, Platform, WanP2pSignal};
use unbezel_transport::{
    ConnectionPath, NodeIdentity, P2pDiscoveryOptions, P2pPathBundle, P2pPunchOptions, P2pV2Secret,
    PeerFingerprint, PeerSession, PersonalLink, PunchRole, QuicConfig, QuicNode,
    RelayControlEndpoint, RelayDiscoveryCard, RelayLease, RelayPresenceClient, RelayPresenceEvent,
    RelayPresenceHandle, RelayProbeReport, RelayProfileUri, TrustStore, generate_p2p_punch_token,
    probe_relay_endpoint, rendezvous_pair_via_relay, rendezvous_via_relay, renew_relay_circuit,
    revoke_relay_circuit,
    storage::{data_dir, write_atomic, write_atomic_with},
};

use crate::{
    personal::{PersonalSpace, WorkspaceRelayInput, relay_token_blake3},
    telemetry::{P2pAttemptOutcome, P2pAttemptRecord},
};

const RELAY_DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const RELAY_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const RELAY_LEASE_TTL_SECS: u32 = 3600;
const P2P_STUN_TIMEOUT: Duration = Duration::from_millis(2500);
const P2P_PUNCH_TIMEOUT: Duration = Duration::from_secs(4);
const P2P_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);
const P2P_PENDING_OFFER_TTL: Duration = Duration::from_secs(8);
const P2P_MAX_FAST_FAILURES: u32 = 3;
/// Long cool-down retry once fast P2P retries are exhausted (recovers when NAT/network improves).
const P2P_LONG_RETRY_SECS: u64 = 600;
/// Age after which a manual dial or fresh inbound rendezvous may preempt a stuck in-flight dial.
const RELAY_DIAL_PREEMPT_AGE: Duration = Duration::from_secs(3);
/// Minimum spacing between in-place TTL renewal attempts for the same circuit.
const RELAY_RENEW_RETRY_INTERVAL: Duration = Duration::from_secs(60);
/// Lead time before circuit expiry for idle rotation fallback on legacy relay servers lacking `/v1/renew`.
const RELAY_FALLBACK_ROTATE_LEAD: Duration = Duration::from_secs(180);
/// Short stagger for the higher-fingerprint peer during background auto-dial to prevent simultaneous glare.
const RELAY_SECONDARY_AUTO_DIAL_STAGGER: Duration = Duration::from_secs(3);
/// Maximum wait for a newly established relay circuit (including a 60s inbound pairing approval
/// window) to be confirmed by Hub before pruning it.
const PENDING_RELAY_CIRCUIT_TTL: Duration = Duration::from_secs(75);
/// Maximum concurrent unauthenticated inbound `"pair"` QUIC handshakes in flight.
const MAX_INBOUND_PAIR_TASKS: usize = 2;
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
            sync_clipboard_over_wan: true,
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

/// Derives the effective `(WanRelayConfig, WanRelaySecret, workspace_synced)` for a runtime by
/// layering `PersonalSpace`'s signed [`WorkspaceRelayView`](crate::personal::WorkspaceRelayView)
/// and verified `0600` workspace secret over per-machine local preferences (`on_demand_only`,
/// `auto_upgrade_lan`, and `sync_clipboard_over_wan`).
pub fn effective_wan_relay_config(
    space: &PersonalSpace,
    local_cfg: &WanRelayConfig,
    local_secret: &WanRelaySecret,
) -> (WanRelayConfig, WanRelaySecret, bool) {
    let mut cfg = local_cfg.clone();
    cfg.normalize();
    if space.joined()
        && let Some(ws) = space.workspace_relay()
    {
        cfg.enabled = ws.enabled;
        cfg.mode.clone_from(&ws.mode);
        cfg.control_addr.clone_from(&ws.control_addr);
        cfg.tls_sha256_pin.clone_from(&ws.tls_sha256_pin);
        cfg.node_name.clone_from(&ws.node_name);
        cfg.enable_p2p = ws.enable_p2p;
        cfg.normalize();

        let secret = if let Some(tok) = space.workspace_relay_secret() {
            WanRelaySecret::new(&tok).unwrap_or_default()
        } else if let Some(ref expected_digest) = ws.token_blake3 {
            if local_secret.has_token()
                && relay_token_blake3(local_secret.token()).eq_ignore_ascii_case(expected_digest)
            {
                local_secret.clone()
            } else {
                WanRelaySecret::default()
            }
        } else {
            WanRelaySecret::default()
        };
        return (cfg, secret, true);
    }
    (cfg, local_secret.clone(), false)
}

/// Converts a non-empty pre-join or upgraded local `(WanRelayConfig, WanRelaySecret)` into a
/// [`WorkspaceRelayInput`] suitable for `PersonalSpace::seed_workspace_relay_if_absent`.
///
/// Returns `None` if local relay settings are still untouched defaults or fail enabled custom
/// endpoint validation so empty configs never pollute a newly paired `PersonalSpace`.
pub fn local_relay_to_workspace_input(
    cfg: &WanRelayConfig,
    secret: &WanRelaySecret,
) -> Option<WorkspaceRelayInput> {
    let mut norm = cfg.clone();
    norm.normalize();
    let has_custom_profile = !norm.control_addr.is_empty()
        || !norm.tls_sha256_pin.is_empty()
        || !norm.node_name.is_empty()
        || secret.has_token();
    if !norm.enabled && !has_custom_profile {
        return None;
    }
    if norm.enabled
        && norm.mode == "custom"
        && (!norm.is_control_addr_valid() || !norm.is_pin_valid())
    {
        return None;
    }
    let tok = secret.token();
    Some(WorkspaceRelayInput {
        enabled: norm.enabled,
        mode: norm.mode,
        control_addr: norm.control_addr,
        tls_sha256_pin: norm.tls_sha256_pin,
        node_name: norm.node_name,
        enable_p2p: norm.enable_p2p,
        bearer_token: (!tok.is_empty()).then(|| tok.to_owned()),
        clear_token: false,
    })
}

const fn platform_wire_label(platform: Platform) -> &'static str {
    match platform {
        Platform::Windows => "Windows",
        Platform::MacOs => "macOS",
        Platform::Linux => "Linux",
        Platform::Android => "Android",
        Platform::Ios => "iOS",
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
    build_relay_endpoint_for_probe(config, secret, None, None, None)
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
    } else if lower.contains("relay quic handshake timed out")
        || lower.contains("relay handshake timed out")
    {
        "中继 QUIC 握手超时（对端未完成握手或旧电路已失效），将切换新通道重试".to_owned()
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

/// Unpaired same-account peer advertising `discoverable: true` on the active relay node.
///
/// Kept strictly separate from physical LAN mDNS/beacon discovery tables so `auto_upgrade_lan`
/// and LAN reconnect never confuse relay presence with local `SocketAddr`s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WanDiscoveredPeer {
    /// Lowercase 64-hex peer TLS SHA-256 fingerprint.
    pub fingerprint: String,
    /// User-verifiable 12-char pairing code (`XXXX-XXXX-XXXX`).
    pub short_code: String,
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub protocol_version: u16,
    pub app_version: String,
    pub supports_tables: bool,
}

/// Combined snapshot returned by [`WanRelayClient::snapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WanRelaySnapshot {
    pub config: WanRelayConfig,
    pub has_token: bool,
    #[serde(default)]
    pub workspace_synced: bool,
    pub status: WanRelayStatus,
    pub peers: Vec<WanPeerReachability>,
    #[serde(default)]
    pub discovered_peers: Vec<WanDiscoveredPeer>,
}

/// Events emitted by [`WanRelayClient`] to its hosting desktop or mobile runtime.
#[derive(Debug)]
pub enum WanRelayEvent {
    StatusChanged(WanRelayStatus),
    ReachabilityChanged(Vec<WanPeerReachability>),
    /// Unpaired `discoverable: true` peers online under the same relay account changed.
    DiscoveredPeersChanged(Vec<WanDiscoveredPeer>),
    /// A Personal Space peer completed mTLS QUIC + `PersonalSpace::admit` over Relay or P2P `DirectWan`.
    SessionEstablished {
        fingerprint: String,
        session: Box<PeerSession>,
        via_p2p: bool,
        manual: bool,
    },
    /// An inbound `"pair"` rendezvous completed its per-session pinned `PersonalLink::Pair` QUIC
    /// handshake and awaits explicit local user pairing confirmation (`PersonalSpace::admit` has
    /// NOT been called yet).
    IncomingPairRequest {
        fingerprint: String,
        session: Box<PeerSession>,
    },
    /// An outbound on-demand or auto relay dial failed.
    DialFailed {
        fingerprint: String,
        manual: bool,
        error: String,
    },
    /// An outbound cross-relay initial pairing (`pair_peer`) failed or was aborted before completion.
    PairFailed {
        fingerprint: String,
        aborted: bool,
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
    PairPeer {
        fingerprint: String,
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
    SetDiscoverable(bool),
    ReconnectPresence,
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
    DialLeaseAllocated {
        dial_gen: u64,
        dial_id: u64,
        fp: String,
        circuit_id: u64,
        generation: u32,
    },
    DialFinished {
        dial_gen: u64,
        dial_id: u64,
        fp: String,
        manual: bool,
        lease_meta: Option<(u64, u32, RelayControlEndpoint)>,
        result: Result<PeerSession, String>,
    },
    PairOutboundFinished {
        dial_gen: u64,
        pair_id: u64,
        fp: String,
        lease_meta: Option<(u64, u32, RelayControlEndpoint)>,
        result: Result<PeerSession, String>,
    },
    PairInboundReady {
        dial_gen: u64,
        pair_id: u64,
        fp: String,
        lease_meta: Option<(u64, u32, RelayControlEndpoint)>,
        result: Result<PeerSession, String>,
    },
    CircuitRenewed {
        dial_gen: u64,
        fp: String,
        circuit_id: u64,
        result: Result<Option<u32>, String>,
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

struct InFlightDial {
    dial_id: u64,
    started_at: Instant,
    manual: bool,
    replace: bool,
    rotation: bool,
    circuit_id: Option<u64>,
    generation: Option<u32>,
    endpoint: Option<RelayControlEndpoint>,
    pending_inbound_lease: Option<RelayLease>,
    abort_handle: Option<tokio::task::AbortHandle>,
}

struct ActiveRelayCircuit {
    circuit_id: u64,
    endpoint: RelayControlEndpoint,
    installed_at: Instant,
    expires_at: Instant,
    ttl_secs: u32,
    renew_in_flight: bool,
    last_renew_attempt: Option<Instant>,
    server_lacks_renew: bool,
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

    /// Initiates a cross-relay initial pairing (`"pair"` rendezvous + per-session pinned
    /// `PersonalLink::Pair` + `PersonalSpace::admit`) with an unpaired same-account peer.
    pub fn pair_peer(&self, fingerprint: String) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::PairPeer { fingerprint })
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

    /// Controls whether this device advertises `discoverable: true` and accepts inbound `"pair"`
    /// rendezvous requests from unpaired peers sharing the same relay account.
    pub fn set_discoverable(&self, discoverable: bool) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::SetDiscoverable(discoverable))
            .map_err(|_| "wan relay actor closed".to_owned())
    }

    /// Forces a fresh relay presence SSE connection after mobile suspension or socket renewal.
    pub fn reconnect_presence(&self) -> Result<(), String> {
        self.cmd_tx
            .send(RelayCmd::ReconnectPresence)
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
    local_config: WanRelayConfig,
    local_secret: WanRelaySecret,
    config: WanRelayConfig,
    secret: WanRelaySecret,
    workspace_synced: bool,
    trust_store: TrustStore,
    relay_node: Option<QuicNode>,
    presence_handle: Option<RelayPresenceHandle>,
    presence_gen: u64,
    dial_gen: u64,
    presence_connected: bool,
    paused: bool,
    discoverable: bool,
    last_space_rev: u64,
    last_relay_rev: u64,
    status: WanRelayStatus,
    online_fps: HashSet<String>,
    discovered_peers: Vec<WanDiscoveredPeer>,
    connected_paths: HashMap<String, ConnectionPath>,
    wan_peers: HashMap<String, WanPeerReachability>,
    in_flight_dials: HashMap<String, InFlightDial>,
    in_flight_outbound_pair: Option<(u64, String, tokio::task::AbortHandle)>,
    in_flight_inbound_pairs: HashMap<String, (u64, u64, tokio::task::AbortHandle)>,
    next_dial_id: u64,
    next_pair_id: u64,
    ever_relayed_fps: HashSet<String>,
    /// Newly established relay circuits waiting for Hub `MarkPeerConnected` confirmation.
    pending_relay_circuits: HashMap<String, ActiveRelayCircuit>,
    /// Relay circuits confirmed active in Hub (revoked only when replaced or disconnected).
    active_relay_circuits: HashMap<String, ActiveRelayCircuit>,
    peer_ready_at: HashMap<String, Instant>,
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
        mut local_config: WanRelayConfig,
        local_secret: WanRelaySecret,
        event_tx: mpsc::UnboundedSender<WanRelayEvent>,
    ) -> Self {
        local_config.normalize();
        let (config, secret, workspace_synced) =
            effective_wan_relay_config(&space, &local_config, &local_secret);
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        let last_space_rev = space.revision();
        let last_relay_rev = space.relay_revision();
        Self {
            local_device,
            identity,
            space,
            local_config,
            local_secret,
            config,
            secret,
            workspace_synced,
            trust_store: TrustStore::allow_pairing_tofu(),
            relay_node: None,
            presence_handle: None,
            presence_gen: 0,
            dial_gen: 0,
            presence_connected: false,
            paused: false,
            discoverable: true,
            last_space_rev,
            last_relay_rev,
            status: WanRelayStatus::default(),
            online_fps: HashSet::new(),
            discovered_peers: Vec::new(),
            connected_paths: HashMap::new(),
            wan_peers: HashMap::new(),
            in_flight_dials: HashMap::new(),
            in_flight_outbound_pair: None,
            in_flight_inbound_pairs: HashMap::new(),
            next_dial_id: 1,
            next_pair_id: 1,
            ever_relayed_fps: HashSet::new(),
            pending_relay_circuits: HashMap::new(),
            active_relay_circuits: HashMap::new(),
            peer_ready_at: HashMap::new(),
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
        let mut space_watcher = self.space.watch();
        let mut space_watch_open = true;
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
                changed = space_watcher.changed(), if space_watch_open => {
                    if changed {
                        self.on_space_changed();
                    } else {
                        space_watch_open = false;
                    }
                }
                _ = tick.tick() => {
                    self.drive_periodic();
                }
            }
        }

        self.abort_in_flight_pairs(false);
        for (_, dial) in self.in_flight_dials.drain() {
            if let Some(handle) = dial.abort_handle {
                handle.abort();
            }
            if let (Some(cid), Some(ep)) = (dial.circuit_id, dial.endpoint) {
                spawn_revoke_circuit(ep, cid);
            }
        }
        if let Some(handle) = self.presence_handle.take() {
            handle.stop();
        }
        if let Some(node) = self.relay_node.take() {
            node.close("wan relay shutdown");
        }
    }

    fn effective_discoverable(&self) -> bool {
        self.discoverable && !self.paused && !self.space.is_blocked()
    }

    fn local_discovery_card(&self) -> RelayDiscoveryCard {
        RelayDiscoveryCard {
            device_id: self.local_device.id.as_str().to_owned(),
            name: self.local_device.name.clone(),
            platform: platform_wire_label(self.local_device.platform).to_owned(),
            protocol_version: PROTOCOL_VERSION,
            app_version: APP_VERSION.to_owned(),
            supports_tables: true,
            discoverable: self.effective_discoverable(),
        }
    }

    fn abort_in_flight_pairs(&mut self, notify: bool) {
        if let Some((_, fp, abort)) = self.in_flight_outbound_pair.take() {
            abort.abort();
            if notify {
                let _ = self.event_tx.send(WanRelayEvent::PairFailed {
                    fingerprint: fp,
                    aborted: true,
                    error: "跨网中继连接已变更，配对已取消".to_owned(),
                });
            }
        }
        for (_, (_, _, abort)) in self.in_flight_inbound_pairs.drain() {
            abort.abort();
        }
    }

    fn clear_discovered_peers(&mut self) {
        if !self.discovered_peers.is_empty() {
            self.discovered_peers.clear();
            let _ = self
                .event_tx
                .send(WanRelayEvent::DiscoveredPeersChanged(Vec::new()));
        }
    }

    fn on_space_changed(&mut self) {
        self.last_space_rev = self.space.revision();
        self.last_relay_rev = self.space.relay_revision();
        let (next_cfg, next_secret, next_ws_synced) =
            effective_wan_relay_config(&self.space, &self.local_config, &self.local_secret);
        let presence_dirty = next_cfg.enabled != self.config.enabled
            || next_cfg.mode != self.config.mode
            || next_cfg.control_addr != self.config.control_addr
            || next_cfg.tls_sha256_pin != self.config.tls_sha256_pin
            || next_secret.token() != self.secret.token();
        let p2p_reenabled = next_cfg.enable_p2p && !self.config.enable_p2p;
        self.config = next_cfg;
        self.secret = next_secret;
        self.workspace_synced = next_ws_synced;
        if p2p_reenabled {
            self.p2p_attempts.clear();
        }
        self.sync_trust_store();
        if presence_dirty {
            self.reconcile_presence();
        } else {
            self.recompute_wan_peers();
            self.recompute_discovered_peers();
        }
    }

    fn respawn_presence_stream_only(&mut self) {
        let Some(endpoint) = self.build_active_endpoint() else {
            return;
        };
        if let Some(handle) = self.presence_handle.take() {
            handle.stop();
        }
        self.presence_gen = self.presence_gen.saturating_add(1);
        self.presence_connected = false;
        let card = self.local_discovery_card();
        let (handle, mut rx) =
            RelayPresenceClient::spawn_with_card(endpoint, self.identity.fingerprint(), Some(card));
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
        let _ = self.event_tx.send(WanRelayEvent::ReachabilityChanged(list));
    }

    #[allow(clippy::too_many_lines)]
    fn reconcile_presence(&mut self) {
        if let Some(handle) = self.presence_handle.take() {
            handle.stop();
        }
        self.presence_gen = self.presence_gen.saturating_add(1);
        self.dial_gen = self.dial_gen.saturating_add(1);
        self.presence_connected = false;
        self.online_fps.clear();
        self.abort_in_flight_pairs(true);
        for (_, dial) in self.in_flight_dials.drain() {
            if let Some(handle) = dial.abort_handle {
                handle.abort();
            }
            if let (Some(cid), Some(ep)) = (dial.circuit_id, dial.endpoint) {
                spawn_revoke_circuit(ep, cid);
            }
        }
        for (_, pending) in self.pending_relay_circuits.drain() {
            spawn_revoke_circuit(pending.endpoint, pending.circuit_id);
        }
        let stale_active: Vec<String> = self
            .active_relay_circuits
            .keys()
            .filter(|fp| {
                !self
                    .connected_paths
                    .get(*fp)
                    .is_some_and(ConnectionPath::is_relay)
            })
            .cloned()
            .collect();
        for fp in stale_active {
            self.revoke_tracked_circuit_if_different(&fp, None);
        }
        for lease in self.active_relay_circuits.values_mut() {
            lease.renew_in_flight = false;
        }
        self.peer_ready_at.clear();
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
            self.clear_discovered_peers();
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
            self.clear_discovered_peers();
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
            self.clear_discovered_peers();
            self.emit_status();
            self.emit_reachability();
            return;
        };

        let card = self.local_discovery_card();
        let (handle, mut rx) =
            RelayPresenceClient::spawn_with_card(endpoint, self.identity.fingerprint(), Some(card));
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
        self.clear_discovered_peers();
        self.emit_status();
        self.emit_reachability();
    }

    fn active_personal_member_fps(&self) -> HashSet<String> {
        if !self.space.joined() {
            return HashSet::new();
        }
        self.space
            .devices()
            .into_iter()
            .map(|d| d.fingerprint.trim().to_ascii_lowercase())
            .filter(|fp| !fp.is_empty())
            .collect()
    }

    fn recompute_discovered_peers(&mut self) {
        if !self.config.enabled {
            self.clear_discovered_peers();
            return;
        }
        let Some(ref handle) = self.presence_handle else {
            self.clear_discovered_peers();
            return;
        };
        let local_fp = self.identity.fingerprint();
        let active_members = self.active_personal_member_fps();
        let mut next = Vec::new();
        for peer in handle.online_peers_meta() {
            let fp = peer.fingerprint.trim().to_ascii_lowercase();
            let Some(parsed_fp) = PeerFingerprint::from_hex(&fp) else {
                continue;
            };
            if parsed_fp == local_fp || active_members.contains(&fp) {
                continue;
            }
            let Some(card) = peer.card else {
                continue;
            };
            if !card.discoverable {
                continue;
            }
            let short_code = parsed_fp.short_code();
            let device_id = if card.device_id.trim().is_empty() {
                short_code.clone()
            } else {
                card.device_id.trim().to_owned()
            };
            let name = if card.name.trim().is_empty() {
                device_id.clone()
            } else {
                card.name.trim().to_owned()
            };
            let platform = if card.platform.trim().is_empty() {
                "unknown".to_owned()
            } else {
                card.platform.trim().to_owned()
            };
            next.push(WanDiscoveredPeer {
                fingerprint: fp,
                short_code,
                device_id,
                name,
                platform,
                protocol_version: card.protocol_version,
                app_version: card.app_version,
                supports_tables: card.supports_tables,
            });
        }
        next.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
        next.dedup_by(|a, b| a.fingerprint == b.fingerprint);
        if next != self.discovered_peers {
            self.discovered_peers.clone_from(&next);
            let _ = self
                .event_tx
                .send(WanRelayEvent::DiscoveredPeersChanged(next));
        }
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
        self.in_flight_dials
            .retain(|fp, _| allowed_fps.contains(fp));
        self.auto_dial_attempts
            .retain(|fp, _| allowed_fps.contains(fp));

        let mut next: HashMap<String, WanPeerReachability> = HashMap::new();
        let mut online_personal = 0usize;
        for fp in &allowed_fps {
            let is_online = self.online_fps.contains(fp);
            if is_online {
                online_personal += 1;
            }
            if self.in_flight_dials.contains_key(fp) {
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
                self.local_config = config;
                if let Some(s) = secret {
                    self.local_secret = s;
                }
                let (next_cfg, next_secret, next_ws_synced) =
                    effective_wan_relay_config(&self.space, &self.local_config, &self.local_secret);
                let presence_dirty = next_cfg.enabled != self.config.enabled
                    || next_cfg.mode != self.config.mode
                    || next_cfg.control_addr != self.config.control_addr
                    || next_cfg.tls_sha256_pin != self.config.tls_sha256_pin
                    || next_secret.token() != self.secret.token();
                let p2p_reenabled = next_cfg.enable_p2p && !self.config.enable_p2p;
                self.config = next_cfg;
                self.secret = next_secret;
                self.workspace_synced = next_ws_synced;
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
                self.on_space_changed();
            }
            RelayCmd::DialPeer {
                fingerprint,
                manual,
            } => {
                self.start_outbound_dial(&fingerprint, manual);
            }
            RelayCmd::PairPeer { fingerprint } => {
                self.start_outbound_pair(&fingerprint);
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
                    let relay_circuit_id = match path {
                        ConnectionPath::Relay { circuit_id, .. } => Some(circuit_id),
                        _ => None,
                    };
                    self.connected_paths.insert(fp.clone(), path);
                    if let Some(circuit_id) = relay_circuit_id {
                        self.ever_relayed_fps.insert(fp.clone());
                        // Confirm pending lease if it matches this live circuit, then revoke any
                        // previously confirmed circuit on a different ID.
                        let promoted = self
                            .pending_relay_circuits
                            .get(&fp)
                            .is_some_and(|p| p.circuit_id == circuit_id)
                            .then(|| self.pending_relay_circuits.remove(&fp))
                            .flatten();
                        self.revoke_tracked_circuit_if_different(&fp, Some(circuit_id));
                        if let Some(lease) = promoted {
                            self.active_relay_circuits.insert(fp.clone(), lease);
                        }
                    } else {
                        // Hub confirmed a direct path (LAN or P2P DirectWan): now safe to revoke
                        // the superseded relay circuit and clear P2P upgrade state.
                        self.revoke_tracked_circuit_if_different(&fp, None);
                        if let Some(pending) = self.pending_relay_circuits.remove(&fp) {
                            spawn_revoke_circuit(pending.endpoint, pending.circuit_id);
                        }
                        self.p2p_attempts.remove(&fp);
                        self.p2p_ready_peers.remove(&fp);
                        self.p2p_in_flight.remove(&fp);
                        self.p2p_pending_offers.remove(&fp);
                    }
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
                    if self.online_fps.contains(&fp) {
                        self.peer_ready_at.insert(fp.clone(), Instant::now());
                    }
                    self.revoke_tracked_circuit_if_different(&fp, None);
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
                let prev_disc = self.effective_discoverable();
                self.paused = paused;
                if paused {
                    self.abort_in_flight_pairs(true);
                }
                if self.effective_discoverable() != prev_disc && self.presence_handle.is_some() {
                    self.respawn_presence_stream_only();
                }
            }
            RelayCmd::SetDiscoverable(discoverable) => {
                let prev_disc = self.effective_discoverable();
                self.discoverable = discoverable;
                if !discoverable {
                    for (_, (_, _, abort)) in self.in_flight_inbound_pairs.drain() {
                        abort.abort();
                    }
                }
                if self.effective_discoverable() != prev_disc && self.presence_handle.is_some() {
                    self.respawn_presence_stream_only();
                }
            }
            RelayCmd::ReconnectPresence => {
                if self.config.enabled {
                    self.reconcile_presence();
                }
            }
            RelayCmd::GetSnapshot { reply } => {
                let mut peers: Vec<WanPeerReachability> =
                    self.wan_peers.values().cloned().collect();
                peers.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
                let _ = reply.send(WanRelaySnapshot {
                    config: self.config.clone(),
                    has_token: self.secret.has_token(),
                    workspace_synced: self.workspace_synced,
                    status: self.status.clone(),
                    peers,
                    discovered_peers: self.discovered_peers.clone(),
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
            InternalMsg::DialLeaseAllocated {
                dial_gen,
                dial_id,
                fp,
                circuit_id,
                generation,
            } => {
                if dial_gen != self.dial_gen {
                    return;
                }
                let buffered_winner = {
                    let Some(cur) = self.in_flight_dials.get_mut(&fp) else {
                        return;
                    };
                    if cur.dial_id != dial_id {
                        return;
                    }
                    cur.circuit_id = Some(circuit_id);
                    cur.generation = Some(generation);
                    cur.pending_inbound_lease
                        .take()
                        .filter(|inbound| should_inbound_preempt_dial(cur, inbound, Instant::now()))
                };
                if let Some(inbound_lease) = buffered_winner {
                    self.spawn_inbound_lease_dial(fp, inbound_lease);
                }
            }
            InternalMsg::DialFinished {
                dial_gen,
                dial_id,
                fp,
                manual,
                lease_meta,
                result,
            } => {
                if dial_gen != self.dial_gen {
                    if let Ok(session) = result {
                        session.close("stale wan relay dial");
                    }
                    return;
                }
                let is_current = self
                    .in_flight_dials
                    .get(&fp)
                    .is_some_and(|cur| cur.dial_id == dial_id);
                if !is_current {
                    // Always discard superseded dial results (both Ok and Err) without touching
                    // the active replacement dial or pending requests; the replacement may have
                    // already revoked the older circuit on the server.
                    if let Ok(session) = result {
                        session.close("superseded wan relay dial");
                    }
                    return;
                }
                let finished_dial = self.in_flight_dials.remove(&fp);
                let was_rotation = finished_dial.as_ref().is_some_and(|d| d.rotation);
                let buffered_inbound = finished_dial.and_then(|d| d.pending_inbound_lease);
                match result {
                    Ok(session) => {
                        self.record_established_relay_session(fp, manual, lease_meta, session);
                    }
                    Err(err) => {
                        if let Some(inbound_lease) = buffered_inbound
                            && !self.connected_paths.contains_key(&fp)
                        {
                            self.spawn_inbound_lease_dial(fp, inbound_lease);
                            return;
                        }
                        if was_rotation && self.connected_paths.contains_key(&fp) {
                            // Proactive idle circuit rotation failed while the existing session is
                            // still live; do not disrupt peer status or emit a dial failure.
                            return;
                        }
                        let safe = redact_relay_secret(&err, self.secret.token());
                        let friendly = format_relay_error(&safe);
                        let retry =
                            self.auto_dial_attempts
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
            InternalMsg::PairOutboundFinished {
                dial_gen,
                pair_id,
                fp,
                lease_meta,
                result,
            } => {
                if dial_gen != self.dial_gen
                    || self
                        .in_flight_outbound_pair
                        .as_ref()
                        .is_none_or(|(id, _, _)| *id != pair_id)
                {
                    if let Ok(session) = result {
                        session.close("stale wan relay pair");
                    }
                    return;
                }
                self.in_flight_outbound_pair = None;
                match result {
                    Ok(session) => {
                        self.sync_trust_store();
                        self.recompute_wan_peers();
                        self.recompute_discovered_peers();
                        self.record_established_relay_session(fp, true, lease_meta, session);
                    }
                    Err(err) => {
                        let safe = redact_relay_secret(&err, self.secret.token());
                        let friendly = format_relay_error(&safe);
                        let _ = self.event_tx.send(WanRelayEvent::PairFailed {
                            fingerprint: fp,
                            aborted: false,
                            error: friendly,
                        });
                    }
                }
            }
            InternalMsg::PairInboundReady {
                dial_gen,
                pair_id,
                fp,
                lease_meta,
                result,
            } => {
                if dial_gen != self.dial_gen
                    || self
                        .in_flight_inbound_pairs
                        .get(&fp)
                        .is_none_or(|(id, _, _)| *id != pair_id)
                {
                    if let Ok(session) = result {
                        session.close("stale inbound wan relay pair");
                    }
                    return;
                }
                self.in_flight_inbound_pairs.remove(&fp);
                if let Ok(session) = result {
                    if let Some((circuit_id, ttl_secs, endpoint)) = lease_meta
                        && session.connection_path().is_relay()
                    {
                        let now = Instant::now();
                        self.pending_relay_circuits.insert(
                            fp.clone(),
                            ActiveRelayCircuit {
                                circuit_id,
                                endpoint,
                                installed_at: now,
                                expires_at: now + Duration::from_secs(u64::from(ttl_secs)),
                                ttl_secs,
                                renew_in_flight: false,
                                last_renew_attempt: None,
                                server_lacks_renew: false,
                            },
                        );
                    }
                    let _ = self.event_tx.send(WanRelayEvent::IncomingPairRequest {
                        fingerprint: fp,
                        session: Box::new(session),
                    });
                }
            }
            InternalMsg::CircuitRenewed {
                dial_gen,
                fp,
                circuit_id,
                result,
            } => {
                if dial_gen != self.dial_gen {
                    return;
                }
                let Some(lease) = self.active_relay_circuits.get_mut(&fp) else {
                    return;
                };
                if lease.circuit_id != circuit_id {
                    return;
                }
                lease.renew_in_flight = false;
                match result {
                    Ok(Some(new_ttl)) => {
                        lease.ttl_secs = new_ttl;
                        lease.expires_at = Instant::now() + Duration::from_secs(u64::from(new_ttl));
                    }
                    Ok(None) => {
                        lease.server_lacks_renew = true;
                    }
                    Err(_) => {}
                }
            }
            InternalMsg::ProbeFinished {
                presence_gen,
                matches_active,
                report,
            } => {
                let affects_live =
                    self.config.enabled && matches_active && presence_gen == self.presence_gen;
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
                        let _ = self
                            .event_tx
                            .send(WanRelayEvent::P2pAttemptRecorded(Box::new(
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
                        // Defer revoking the existing relay circuit and committing `connected_paths`
                        // until the consumer installs this P2P session and Hub confirms via
                        // `MarkPeerConnected(DirectWan)`. If the consumer defers/rejects P2P due to
                        // an active stream, the working relay circuit remains completely intact.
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
                // Reconnecting presence (e.g. after sleep/wake or network switch) clears old P2P
                // backoffs so persistent peers immediately re-attempt direct P2P upgrade.
                self.p2p_attempts.clear();
                self.emit_status();
            }
            RelayPresenceEvent::OnlinePeers(fps) => {
                let local_hex = self.identity.fingerprint().full_hex();
                let now = Instant::now();
                self.online_fps = fps
                    .into_iter()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| s.len() == 64 && !s.eq_ignore_ascii_case(&local_hex))
                    .collect();
                self.peer_ready_at
                    .retain(|fp, _| self.online_fps.contains(fp));
                for fp in &self.online_fps {
                    self.peer_ready_at.entry(fp.clone()).or_insert(now);
                }
                self.recompute_wan_peers();
                self.recompute_discovered_peers();
            }
            RelayPresenceEvent::IncomingRendezvous {
                peer_fp,
                purpose,
                lease,
            } => {
                if !self.config.enabled || self.paused {
                    return;
                }
                if purpose == "pair" {
                    self.handle_incoming_pair_rendezvous(&peer_fp, lease);
                    return;
                }
                if purpose != "control" {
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
                {
                    return;
                }
                // Ignore duplicate SSE deliveries for a circuit we already confirmed or have pending.
                if self
                    .active_relay_circuits
                    .get(&fp)
                    .is_some_and(|c| c.circuit_id == lease.circuit.id)
                    || self
                        .pending_relay_circuits
                        .get(&fp)
                        .is_some_and(|c| c.circuit_id == lease.circuit.id)
                {
                    return;
                }
                let now = Instant::now();
                if let Some(existing) = self.in_flight_dials.get_mut(&fp) {
                    if existing.circuit_id == Some(lease.circuit.id) {
                        return;
                    }
                    if existing.circuit_id.is_none()
                        && now.saturating_duration_since(existing.started_at)
                            < RELAY_DIAL_PREEMPT_AGE
                    {
                        // Outbound HTTP `/v1/rendezvous` has not yet returned its `(circuit_id,
                        // generation)`: buffer the newest inbound lease so `DialLeaseAllocated`
                        // can deterministically pick the higher generation without deadlock.
                        let should_store = existing
                            .pending_inbound_lease
                            .as_ref()
                            .is_none_or(|prev| prev.circuit.generation <= lease.circuit.generation);
                        if should_store {
                            existing.pending_inbound_lease = Some(lease);
                        }
                        return;
                    }
                    if !should_inbound_preempt_dial(existing, &lease, now) {
                        return;
                    }
                }
                self.spawn_inbound_lease_dial(fp, lease);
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
                self.peer_ready_at.clear();
                self.recompute_wan_peers();
                self.clear_discovered_peers();
                self.emit_status();
            }
        }
    }

    fn allocate_pair_id(&mut self) -> u64 {
        let id = self.next_pair_id;
        self.next_pair_id = self.next_pair_id.wrapping_add(1).max(1);
        id
    }

    #[allow(clippy::too_many_lines)]
    fn start_outbound_pair(&mut self, fingerprint: &str) {
        let fp = fingerprint.trim().to_ascii_lowercase();
        if fp.is_empty() {
            let _ = self.event_tx.send(WanRelayEvent::PairFailed {
                fingerprint: fp,
                aborted: false,
                error: "无法识别目标设备指纹".to_owned(),
            });
            return;
        }
        if self.space.is_blocked() {
            let _ = self.event_tx.send(WanRelayEvent::PairFailed {
                fingerprint: fp,
                aborted: false,
                error: "本机个人空间名册状态异常，请先重试保存".to_owned(),
            });
            return;
        }
        let Some(expected_fp) = PeerFingerprint::from_hex(&fp) else {
            let _ = self.event_tx.send(WanRelayEvent::PairFailed {
                fingerprint: fp,
                aborted: false,
                error: "无法识别目标设备指纹".to_owned(),
            });
            return;
        };
        if expected_fp == self.identity.fingerprint() {
            let _ = self.event_tx.send(WanRelayEvent::PairFailed {
                fingerprint: fp,
                aborted: false,
                error: "不能与本机自身配对".to_owned(),
            });
            return;
        }
        if self.active_personal_member_fps().contains(&fp) {
            let _ = self.event_tx.send(WanRelayEvent::PairFailed {
                fingerprint: fp,
                aborted: false,
                error: "该设备已在我的设备名册中".to_owned(),
            });
            return;
        }
        if self.in_flight_outbound_pair.is_some() {
            let _ = self.event_tx.send(WanRelayEvent::PairFailed {
                fingerprint: fp,
                aborted: false,
                error: "请先完成当前配对".to_owned(),
            });
            return;
        }
        let Some(endpoint) = self.build_active_endpoint() else {
            let _ = self.event_tx.send(WanRelayEvent::PairFailed {
                fingerprint: fp,
                aborted: false,
                error: "跨网连接未就绪，请先完成中继节点配置并开启服务".to_owned(),
            });
            return;
        };
        let node = match self.ensure_relay_node() {
            Ok(n) => n,
            Err(err) => {
                let _ = self.event_tx.send(WanRelayEvent::PairFailed {
                    fingerprint: fp,
                    aborted: false,
                    error: err,
                });
                return;
            }
        };

        let pair_id = self.allocate_pair_id();
        let space = self.space.clone();
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let dial_gen = self.dial_gen;
        let secret_tok = self.secret.token().to_owned();
        let local_fp = self.identity.fingerprint();
        let ep_for_meta = endpoint.clone();
        let fp_task = fp.clone();
        let handle = tokio::spawn(async move {
            let outcome = async {
                let lease = rendezvous_pair_via_relay(
                    &endpoint,
                    local_fp,
                    expected_fp,
                    Some(RELAY_LEASE_TTL_SECS),
                    true,
                )
                .await
                .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                let allocated_cid = lease.circuit.id;
                let res = async {
                    let (session, info) = node
                        .connect_via_relay_lease(
                            &lease,
                            expected_fp,
                            PersonalLink::Pair,
                            RELAY_DIAL_TIMEOUT,
                        )
                        .await
                        .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                    if session.remote_device().id == device.id {
                        session.close("duplicate device name");
                        return Err("两台设备同名，请先修改其中一台的设备名".to_owned());
                    }
                    if session.personal_link() != Some(PersonalLink::Pair) {
                        session.close("unexpected link mode");
                        return Err("跨网配对握手模式不匹配".to_owned());
                    }
                    space.admit(&session, &device).await?;
                    Ok((
                        session,
                        (info.circuit.id, info.expires_in_secs, ep_for_meta),
                    ))
                }
                .await;
                if res.is_err() {
                    let _ = revoke_relay_circuit(&endpoint, allocated_cid).await;
                }
                res
            }
            .await;
            let (lease_meta, result) = match outcome {
                Ok((session, meta)) => (Some(meta), Ok(session)),
                Err(err) => (None, Err(err)),
            };
            let _ = tx.send(InternalMsg::PairOutboundFinished {
                dial_gen,
                pair_id,
                fp: fp_task,
                lease_meta,
                result,
            });
        });
        self.in_flight_outbound_pair = Some((pair_id, fp, handle.abort_handle()));
    }

    fn handle_incoming_pair_rendezvous(&mut self, peer_fp: &str, lease: RelayLease) {
        if !self.effective_discoverable() {
            return;
        }
        let fp = peer_fp.trim().to_ascii_lowercase();
        let Some(expected_fp) = PeerFingerprint::from_hex(&fp) else {
            return;
        };
        if expected_fp == self.identity.fingerprint()
            || self.active_personal_member_fps().contains(&fp)
        {
            return;
        }
        if self
            .in_flight_outbound_pair
            .as_ref()
            .is_some_and(|(_, out_fp, _)| out_fp == &fp)
        {
            return;
        }
        if self
            .in_flight_inbound_pairs
            .get(&fp)
            .is_some_and(|(_, cid, _)| *cid == lease.circuit.id)
            || self
                .pending_relay_circuits
                .get(&fp)
                .is_some_and(|c| c.circuit_id == lease.circuit.id)
        {
            return;
        }
        if !self.in_flight_inbound_pairs.contains_key(&fp)
            && self.in_flight_inbound_pairs.len() >= MAX_INBOUND_PAIR_TASKS
        {
            return;
        }
        let Ok(node) = self.ensure_relay_node() else {
            return;
        };
        let endpoint = self.build_active_endpoint();
        let pair_id = self.allocate_pair_id();
        let circuit_id = lease.circuit.id;
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let dial_gen = self.dial_gen;
        let secret_tok = self.secret.token().to_owned();
        let lease_meta = endpoint.map(|ep| (lease.circuit.id, lease.expires_in_secs, ep));
        let fp_task = fp.clone();
        let handle = tokio::spawn(async move {
            let result = async {
                let (session, _info) = node
                    .connect_via_relay_lease(
                        &lease,
                        expected_fp,
                        PersonalLink::Pair,
                        RELAY_DIAL_TIMEOUT,
                    )
                    .await
                    .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                if session.remote_device().id == device.id {
                    session.close("duplicate device name");
                    return Err("两台设备同名，请先修改其中一台的设备名".to_owned());
                }
                if session.personal_link() != Some(PersonalLink::Pair) {
                    session.close("unexpected link mode");
                    return Err("跨网配对握手模式不匹配".to_owned());
                }
                // CRITICAL: Do NOT call `space.admit` here. Emit `IncomingPairRequest` so the
                // local runtime prompts the user to verify the 12-char pairing code first.
                Ok(session)
            }
            .await;
            let _ = tx.send(InternalMsg::PairInboundReady {
                dial_gen,
                pair_id,
                fp: fp_task,
                lease_meta,
                result,
            });
        });
        if let Some((_, _, prev_abort)) = self
            .in_flight_inbound_pairs
            .insert(fp, (pair_id, circuit_id, handle.abort_handle()))
        {
            prev_abort.abort();
        }
    }

    #[allow(clippy::too_many_lines)]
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
        if self.connected_paths.contains_key(&fp) {
            return;
        }
        // Do not start a replacement dial while a just-succeeded relay session is awaiting Hub
        // `MarkPeerConnected` confirmation.
        if let Some(pending) = self.pending_relay_circuits.get(&fp)
            && (!manual || pending.installed_at.elapsed() < RELAY_DIAL_PREEMPT_AGE)
        {
            return;
        }
        if let Some(existing) = self.in_flight_dials.get(&fp) {
            let allow_preempt = manual
                && (!existing.replace
                    || !existing.manual
                    || existing.started_at.elapsed() >= RELAY_DIAL_PREEMPT_AGE);
            if !allow_preempt {
                return;
            }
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

        let had_prior_failure = self
            .auto_dial_attempts
            .get(&fp)
            .is_some_and(|r| r.failures > 0);
        let replace = manual || had_prior_failure || self.ever_relayed_fps.contains(&fp);
        let dial_id = self.allocate_dial_id();
        let space = self.space.clone();
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let dial_gen = self.dial_gen;
        let secret_tok = self.secret.token().to_owned();
        let local_fp = self.identity.fingerprint();
        let ep_for_meta = endpoint.clone();
        let ep_for_dial = endpoint.clone();
        let fp_task = fp.clone();
        let handle = tokio::spawn(async move {
            let outcome = async {
                let lease = rendezvous_via_relay(
                    &endpoint,
                    local_fp,
                    expected_fp,
                    Some(RELAY_LEASE_TTL_SECS),
                    replace,
                )
                .await
                .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                let allocated_cid = lease.circuit.id;
                let _ = tx.send(InternalMsg::DialLeaseAllocated {
                    dial_gen,
                    dial_id,
                    fp: fp_task.clone(),
                    circuit_id: allocated_cid,
                    generation: lease.circuit.generation,
                });
                let res = async {
                    let (session, info) = node
                        .resume_via_relay_lease(&lease, expected_fp, RELAY_DIAL_TIMEOUT)
                        .await
                        .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                    if session.remote_device().id == device.id {
                        session.close("duplicate device name");
                        return Err("两台设备同名，请先修改其中一台的设备名".to_owned());
                    }
                    space.admit(&session, &device).await?;
                    Ok((
                        session,
                        (info.circuit.id, info.expires_in_secs, ep_for_meta),
                    ))
                }
                .await;
                if res.is_err() {
                    let _ = revoke_relay_circuit(&endpoint, allocated_cid).await;
                }
                res
            }
            .await;
            let (lease_meta, result) = match outcome {
                Ok((session, meta)) => (Some(meta), Ok(session)),
                Err(err) => (None, Err(err)),
            };
            let _ = tx.send(InternalMsg::DialFinished {
                dial_gen,
                dial_id,
                fp: fp_task,
                manual,
                lease_meta,
                result,
            });
        });
        if let Some(prev) = self.in_flight_dials.insert(
            fp.clone(),
            InFlightDial {
                dial_id,
                started_at: Instant::now(),
                manual,
                replace,
                rotation: false,
                circuit_id: None,
                generation: None,
                endpoint: Some(ep_for_dial),
                pending_inbound_lease: None,
                abort_handle: Some(handle.abort_handle()),
            },
        ) && let Some(abort) = prev.abort_handle
        {
            abort.abort();
        }
        self.wan_peers.insert(
            fp.clone(),
            WanPeerReachability {
                fingerprint: fp.clone(),
                status: WanPeerStatus::Connecting,
                detail: None,
            },
        );
        self.emit_reachability();
    }

    fn spawn_inbound_lease_dial(&mut self, fp: String, lease: RelayLease) {
        let Some(expected_fp) = PeerFingerprint::from_hex(&fp) else {
            return;
        };
        let Ok(node) = self.ensure_relay_node() else {
            return;
        };
        let endpoint = self.build_active_endpoint();
        let dial_id = self.allocate_dial_id();
        let circuit_id = lease.circuit.id;
        let generation = lease.circuit.generation;
        let space = self.space.clone();
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let dial_gen = self.dial_gen;
        let secret_tok = self.secret.token().to_owned();
        let lease_meta = endpoint
            .clone()
            .map(|ep| (lease.circuit.id, lease.expires_in_secs, ep));
        let ep_for_dial = endpoint;
        let fp_task = fp.clone();
        let handle = tokio::spawn(async move {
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
                dial_id,
                fp: fp_task,
                manual: false,
                lease_meta,
                result,
            });
        });
        if let Some(prev) = self.in_flight_dials.insert(
            fp.clone(),
            InFlightDial {
                dial_id,
                started_at: Instant::now(),
                manual: false,
                replace: false,
                rotation: false,
                circuit_id: Some(circuit_id),
                generation: Some(generation),
                endpoint: ep_for_dial,
                pending_inbound_lease: None,
                abort_handle: Some(handle.abort_handle()),
            },
        ) && let Some(abort) = prev.abort_handle
        {
            abort.abort();
        }
        if !self.connected_paths.contains_key(&fp) {
            self.wan_peers.insert(
                fp.clone(),
                WanPeerReachability {
                    fingerprint: fp,
                    status: WanPeerStatus::Connecting,
                    detail: None,
                },
            );
            self.emit_reachability();
        }
    }

    fn drive_periodic(&mut self) {
        let rev = self.space.revision();
        let relay_rev = self.space.relay_revision();
        if rev != self.last_space_rev || relay_rev != self.last_relay_rev {
            self.on_space_changed();
        }
        if self.paused || !self.config.enabled || self.space.is_blocked() || !self.space.joined() {
            return;
        }
        let now = Instant::now();

        // 1. Background auto-dial when `on_demand_only == false`.
        if !self.config.on_demand_only && self.build_active_endpoint().is_some() {
            let local_fp = self.identity.fingerprint().full_hex().to_ascii_lowercase();
            let candidates: Vec<String> = self
                .allowed_personal_fps()
                .into_iter()
                .filter(|fp| {
                    let stagger_ready = local_fp.as_str() < fp.as_str()
                        || self.peer_ready_at.get(fp).is_some_and(|since| {
                            now.saturating_duration_since(*since)
                                >= RELAY_SECONDARY_AUTO_DIAL_STAGGER
                        });
                    self.online_fps.contains(fp)
                        && !self.connected_paths.contains_key(fp)
                        && !self.in_flight_dials.contains_key(fp)
                        && !self.pending_relay_circuits.contains_key(fp)
                        && stagger_ready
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
                    duration_ms: u64::try_from(
                        now.saturating_duration_since(offer.created_at).as_millis(),
                    )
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
                        && retry.next.is_none_or(|next| next > now)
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

        // 3. In-place TTL renewal for long-lived relayed connections (falls back to idle circuit
        //    rotation on older relay servers that do not expose `/v1/renew`).
        self.drive_relay_circuit_renewals(now);
    }

    fn allocate_dial_id(&mut self) -> u64 {
        let id = self.next_dial_id;
        self.next_dial_id = self.next_dial_id.wrapping_add(1).max(1);
        id
    }

    fn record_established_relay_session(
        &mut self,
        fp: String,
        manual: bool,
        lease_meta: Option<(u64, u32, RelayControlEndpoint)>,
        session: PeerSession,
    ) {
        self.auto_dial_attempts.remove(&fp);
        self.ever_relayed_fps.insert(fp.clone());
        let is_relay = session.connection_path().is_relay();
        // Stage the new lease in `pending_relay_circuits` without revoking any active circuit or
        // overwriting `connected_paths`; `MarkPeerConnected` promotes it once Hub confirms install.
        if let Some((circuit_id, ttl_secs, endpoint)) = lease_meta
            && is_relay
        {
            let now = Instant::now();
            self.pending_relay_circuits.insert(
                fp.clone(),
                ActiveRelayCircuit {
                    circuit_id,
                    endpoint,
                    installed_at: now,
                    expires_at: now + Duration::from_secs(u64::from(ttl_secs)),
                    ttl_secs,
                    renew_in_flight: false,
                    last_renew_attempt: None,
                    server_lacks_renew: false,
                },
            );
        }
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

    fn revoke_tracked_circuit_if_different(&mut self, fp: &str, keep_circuit_id: Option<u64>) {
        let should_revoke = self
            .active_relay_circuits
            .get(fp)
            .is_some_and(|c| Some(c.circuit_id) != keep_circuit_id);
        if !should_revoke {
            return;
        }
        let Some(old) = self.active_relay_circuits.remove(fp) else {
            return;
        };
        spawn_revoke_circuit(old.endpoint, old.circuit_id);
    }

    fn drive_relay_circuit_renewals(&mut self, now: Instant) {
        // Expire any staged pending relay leases that were never confirmed by Hub.
        let expired_pending: Vec<String> = self
            .pending_relay_circuits
            .iter()
            .filter(|(_, lease)| {
                now.saturating_duration_since(lease.installed_at) >= PENDING_RELAY_CIRCUIT_TTL
            })
            .map(|(fp, _)| fp.clone())
            .collect();
        for fp in expired_pending {
            if let Some(stale) = self.pending_relay_circuits.remove(&fp) {
                spawn_revoke_circuit(stale.endpoint, stale.circuit_id);
            }
        }

        let Some(active_endpoint) = self.build_active_endpoint() else {
            return;
        };
        let local_fp = self.identity.fingerprint();
        let mut to_renew: Vec<(String, u64, RelayControlEndpoint)> = Vec::new();
        let mut to_rotate: Vec<String> = Vec::new();
        for (fp, lease) in &mut self.active_relay_circuits {
            let still_same_circuit = matches!(
                self.connected_paths.get(fp),
                Some(ConnectionPath::Relay { circuit_id, .. }) if *circuit_id == lease.circuit_id
            );
            if !still_same_circuit || lease.renew_in_flight || lease.endpoint != active_endpoint {
                continue;
            }
            let remaining = lease.expires_at.saturating_duration_since(now);
            let is_primary = PeerFingerprint::from_hex(fp).is_some_and(|r| local_fp.0 < r.0);
            let cooled_down = lease.last_renew_attempt.is_none_or(|prev| {
                now.saturating_duration_since(prev) >= RELAY_RENEW_RETRY_INTERVAL
            });
            if lease.server_lacks_renew {
                let rotate_lead = if is_primary {
                    RELAY_FALLBACK_ROTATE_LEAD
                } else {
                    RELAY_FALLBACK_ROTATE_LEAD / 2
                };
                if remaining <= rotate_lead
                    && cooled_down
                    && !self.busy_peers.contains(fp)
                    && !self.in_flight_dials.contains_key(fp)
                {
                    lease.last_renew_attempt = Some(now);
                    to_rotate.push(fp.clone());
                }
                continue;
            }
            let renew_lead = Duration::from_secs(u64::from(lease.ttl_secs / 4).clamp(60, 900));
            let due = if is_primary {
                remaining <= renew_lead
            } else {
                remaining <= renew_lead / 2
            };
            if due && cooled_down {
                lease.renew_in_flight = true;
                lease.last_renew_attempt = Some(now);
                to_renew.push((fp.clone(), lease.circuit_id, lease.endpoint.clone()));
            }
        }
        for (fp, circuit_id, ep) in to_renew {
            let tx = self.internal_tx.clone();
            let dial_gen = self.dial_gen;
            let secret_tok = ep.bearer_token.clone();
            tokio::spawn(async move {
                let result = renew_relay_circuit(&ep, circuit_id, Some(RELAY_LEASE_TTL_SECS))
                    .await
                    .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok));
                let _ = tx.send(InternalMsg::CircuitRenewed {
                    dial_gen,
                    fp,
                    circuit_id,
                    result,
                });
            });
        }
        for fp in to_rotate {
            self.start_relay_circuit_rotation(&fp, &active_endpoint);
        }
    }

    fn start_relay_circuit_rotation(&mut self, fp: &str, endpoint: &RelayControlEndpoint) {
        let Some(expected_fp) = PeerFingerprint::from_hex(fp) else {
            return;
        };
        let Ok(node) = self.ensure_relay_node() else {
            return;
        };
        let dial_id = self.allocate_dial_id();
        let space = self.space.clone();
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let dial_gen = self.dial_gen;
        let secret_tok = endpoint.bearer_token.clone();
        let local_fp = self.identity.fingerprint();
        let ep = endpoint.clone();
        let ep_for_meta = endpoint.clone();
        let ep_for_dial = endpoint.clone();
        let fp_owned = fp.to_owned();
        let handle = tokio::spawn(async move {
            let outcome = async {
                let lease = rendezvous_via_relay(
                    &ep,
                    local_fp,
                    expected_fp,
                    Some(RELAY_LEASE_TTL_SECS),
                    true,
                )
                .await
                .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                let allocated_cid = lease.circuit.id;
                let _ = tx.send(InternalMsg::DialLeaseAllocated {
                    dial_gen,
                    dial_id,
                    fp: fp_owned.clone(),
                    circuit_id: allocated_cid,
                    generation: lease.circuit.generation,
                });
                let res = async {
                    let (session, info) = node
                        .resume_via_relay_lease(&lease, expected_fp, RELAY_DIAL_TIMEOUT)
                        .await
                        .map_err(|e| redact_relay_secret(&e.to_string(), &secret_tok))?;
                    if session.remote_device().id == device.id {
                        session.close("duplicate device name");
                        return Err("两台设备同名，请先修改其中一台的设备名".to_owned());
                    }
                    space.admit(&session, &device).await?;
                    Ok((
                        session,
                        (info.circuit.id, info.expires_in_secs, ep_for_meta),
                    ))
                }
                .await;
                if res.is_err() {
                    let _ = revoke_relay_circuit(&ep, allocated_cid).await;
                }
                res
            }
            .await;
            let (lease_meta, result) = match outcome {
                Ok((session, meta)) => (Some(meta), Ok(session)),
                Err(err) => (None, Err(err)),
            };
            let _ = tx.send(InternalMsg::DialFinished {
                dial_gen,
                dial_id,
                fp: fp_owned,
                manual: false,
                lease_meta,
                result,
            });
        });
        if let Some(prev) = self.in_flight_dials.insert(
            fp.to_owned(),
            InFlightDial {
                dial_id,
                started_at: Instant::now(),
                manual: false,
                replace: true,
                rotation: true,
                circuit_id: None,
                generation: None,
                endpoint: Some(ep_for_dial),
                pending_inbound_lease: None,
                abort_handle: Some(handle.abort_handle()),
            },
        ) && let Some(abort) = prev.abort_handle
        {
            abort.abort();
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
            n if n < P2P_MAX_FAST_FAILURES => 300,
            _ => P2P_LONG_RETRY_SECS,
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
            // Only sent on a connection that is about to take over, never on the current one.
            WanP2pSignal::Ready => {}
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
                        let bundle =
                            P2pPathBundle::prepare(effective_stun, punch_token, &disc_opts)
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
                        record.symmetric_v2_eligible = offer
                            .bundle
                            .is_symmetric_v2_eligible(&candidates, &punch_opts);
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
                    if is_busy_reject(&reason) {
                        // Remote peer is actively streaming/controlled: defer briefly without
                        // burning the permanent NAT auto-failure retry budget.
                        let entry = self.p2p_attempts.entry(fp.clone()).or_insert(RetryBackoff {
                            next: None,
                            failures: 0,
                        });
                        entry.next = Some(Instant::now() + P2P_BUSY_RETRY);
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

/// How soon to ask again after the peer declined only because it was in use.
pub const P2P_BUSY_RETRY: Duration = Duration::from_secs(5);

/// The peer is in use. That says nothing about whether a direct path exists, so it must not
/// count as a failed attempt.
#[must_use]
pub fn is_busy_reject(reason: &str) -> bool {
    // Phones send the second wording.
    ["peer busy", "active mobile stream/control session"]
        .iter()
        .any(|busy| reason.eq_ignore_ascii_case(busy))
}

fn spawn_revoke_circuit(endpoint: RelayControlEndpoint, circuit_id: u64) {
    tokio::spawn(async move {
        let _ = revoke_relay_circuit(&endpoint, circuit_id).await;
    });
}

fn should_inbound_preempt_dial(
    existing: &InFlightDial,
    inbound: &RelayLease,
    now: Instant,
) -> bool {
    if existing.circuit_id == Some(inbound.circuit.id) {
        return false;
    }
    if let Some(cur_gen) = existing.generation {
        if inbound.circuit.generation > cur_gen {
            return true;
        }
        if inbound.circuit.generation < cur_gen {
            return false;
        }
        return !existing.manual
            || now.saturating_duration_since(existing.started_at) >= RELAY_DIAL_PREEMPT_AGE;
    }
    now.saturating_duration_since(existing.started_at) >= RELAY_DIAL_PREEMPT_AGE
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
            let mode = std::fs::metadata(&secret_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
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
        let (local_identity, remote_identity) =
            if peer_id.fingerprint().0 < local_id.fingerprint().0 {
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
        let space = PersonalSpace::open(dir.path().join("roster.json"), identity.clone()).unwrap();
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

    #[tokio::test]
    async fn wan_relay_stale_dial_error_is_ignored_after_preemption_and_p2p_recovers_on_presence() {
        let dir = tempfile::tempdir().unwrap();
        let identity = NodeIdentity::generate("relay-preempt").unwrap();
        let space = PersonalSpace::open(dir.path().join("roster.json"), identity.clone()).unwrap();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let mut actor = WanRelayActor::new(
            test_device("relay-preempt"),
            identity,
            space,
            WanRelayConfig {
                enabled: true,
                mode: "custom".to_owned(),
                control_addr: "127.0.0.1:44781".to_owned(),
                tls_sha256_pin: "a".repeat(64),
                ..WanRelayConfig::default()
            },
            WanRelaySecret::new("tok-preempt").unwrap(),
            event_tx,
        );

        let peer_fp = "b".repeat(64);
        let dial_gen = actor.dial_gen;
        // Simulate a newer manual dial (dial_id=2) that preempted a stuck background dial (dial_id=1).
        actor.in_flight_dials.insert(
            peer_fp.clone(),
            InFlightDial {
                dial_id: 2,
                started_at: Instant::now(),
                manual: true,
                replace: true,
                rotation: false,
                circuit_id: Some(200),
                generation: Some(2),
                endpoint: None,
                pending_inbound_lease: None,
                abort_handle: None,
            },
        );
        actor.wan_peers.insert(
            peer_fp.clone(),
            WanPeerReachability {
                fingerprint: peer_fp.clone(),
                status: WanPeerStatus::Connecting,
                detail: None,
            },
        );

        // Stale failure from preempted dial_id=1 must NOT clear dial_id=2 or emit DialFailed.
        actor.handle_internal(InternalMsg::DialFinished {
            dial_gen,
            dial_id: 1,
            fp: peer_fp.clone(),
            manual: false,
            lease_meta: None,
            result: Err("relay QUIC handshake timed out".to_owned()),
        });
        assert_eq!(
            actor.in_flight_dials.get(&peer_fp).map(|d| d.dial_id),
            Some(2),
            "preempted stale dial error must not remove active newer dial"
        );
        assert_eq!(
            actor.wan_peers.get(&peer_fp).map(|w| w.status),
            Some(WanPeerStatus::Connecting)
        );
        assert!(
            event_rx.try_recv().is_err(),
            "stale dial error must not emit DialFailed"
        );

        // P2P backoff caps at P2P_LONG_RETRY_SECS instead of giving up permanently, and resets
        // cleanly when presence reconnects (e.g. after sleep/wake or network switch).
        let now = Instant::now();
        for _ in 0..5 {
            actor.record_p2p_failure(&peer_fp, now);
        }
        let retry = actor.p2p_attempts.get(&peer_fp).expect("retry recorded");
        assert!(retry.failures >= 5);
        assert_eq!(
            retry.next.unwrap().saturating_duration_since(now),
            Duration::from_secs(P2P_LONG_RETRY_SECS)
        );
        actor.handle_presence_event(RelayPresenceEvent::Connected {
            tls_rtt: Duration::from_millis(12),
        });
        assert!(
            actor.p2p_attempts.is_empty(),
            "presence reconnect must clear stale P2P backoff"
        );

        // Error formatting clearly distinguishes relay QUIC handshake timeout.
        assert!(format_relay_error("relay QUIC handshake timed out").contains("QUIC 握手超时"));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn wan_relay_superseded_ok_dial_is_closed_inbound_preempts_newer_gen_and_busy_blocks_legacy_rotation()
     {
        use unbezel_relay_proto::Circuit;

        let dir = tempfile::tempdir().unwrap();
        let id_a = NodeIdentity::generate("relay-guard-a").unwrap();
        let id_b = NodeIdentity::generate("relay-guard-b").unwrap();
        let (local_id, remote_id) = if id_a.fingerprint().0 < id_b.fingerprint().0 {
            (id_a, id_b)
        } else {
            (id_b, id_a)
        };
        let remote_fp = remote_id.fingerprint().full_hex();
        let local_dev = test_device("relay-guard-local");
        let remote_dev = test_device("relay-guard-remote");

        let space = PersonalSpace::open(dir.path().join("roster.json"), local_id.clone()).unwrap();
        let rdir = tempfile::tempdir().unwrap();
        let rspace =
            PersonalSpace::open(rdir.path().join("roster.json"), remote_id.clone()).unwrap();
        let local_fp = local_id.fingerprint();
        let remote_peer_fp = remote_id.fingerprint();
        let trust_l = TrustStore::allow_pairing_tofu();
        trust_l.sync_approved_codes([remote_peer_fp.full_hex()]);
        let trust_r = TrustStore::allow_pairing_tofu();
        trust_r.sync_approved_codes([local_fp.full_hex()]);
        let node_l = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            local_dev.clone(),
            local_id.clone(),
            trust_l,
            QuicConfig::app_listener(),
        )
        .unwrap();
        let node_r = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            remote_dev.clone(),
            remote_id.clone(),
            trust_r,
            QuicConfig::app_listener(),
        )
        .unwrap();
        let (s_r, s_l) = tokio::join!(
            node_r.connect_personal(
                node_l.local_addr().unwrap(),
                unbezel_transport::PersonalLink::Pair,
            ),
            node_l.accept()
        );
        let s_r = s_r.unwrap();
        let s_l = s_l.unwrap().unwrap();
        let (al, ar) = tokio::join!(
            space.admit(&s_l, &local_dev),
            rspace.admit(&s_r, &remote_dev)
        );
        al.unwrap();
        ar.unwrap();

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let ep = RelayControlEndpoint {
            control_addr: "127.0.0.1:44781".to_owned(),
            bearer_token: "tok-guard".to_owned(),
            tls_sha256_pin: "a".repeat(64),
        };
        let mut actor = WanRelayActor::new(
            local_dev,
            local_id,
            space,
            WanRelayConfig {
                enabled: true,
                mode: "custom".to_owned(),
                control_addr: ep.control_addr.clone(),
                tls_sha256_pin: ep.tls_sha256_pin.clone(),
                ..WanRelayConfig::default()
            },
            WanRelaySecret::new(&ep.bearer_token).unwrap(),
            event_tx,
        );
        let dial_gen = actor.dial_gen;

        // 1. Blocker #1: A superseded Ok(session) MUST be closed without clearing the replacement dial.
        actor.in_flight_dials.insert(
            remote_fp.clone(),
            InFlightDial {
                dial_id: 2,
                started_at: Instant::now(),
                manual: true,
                replace: true,
                rotation: false,
                circuit_id: Some(200),
                generation: Some(2),
                endpoint: None,
                pending_inbound_lease: None,
                abort_handle: None,
            },
        );
        actor.handle_internal(InternalMsg::DialFinished {
            dial_gen,
            dial_id: 1,
            fp: remote_fp.clone(),
            manual: false,
            lease_meta: Some((100, 3600, ep.clone())),
            result: Ok(s_l.clone()),
        });
        assert!(
            s_l.is_closed(),
            "superseded Ok(session) must be closed immediately"
        );
        assert_eq!(
            actor.in_flight_dials.get(&remote_fp).map(|d| d.dial_id),
            Some(2),
            "superseded Ok(session) must not remove the replacement dial"
        );
        assert!(
            event_rx.try_recv().is_err(),
            "superseded Ok(session) must not emit SessionEstablished"
        );

        // 1b. Second completion order (with a real relayed session): replacement dial (dial_id=2)
        //     succeeds first, stages its pending relay circuit, blocks duplicate periodic/manual
        //     auto-dials while awaiting Hub confirmation, and rejects a later superseded dial_id=1
        //     without disturbing the staged pending lease.
        let relay_srv = unbezel_relay::RelayServer::start(unbezel_relay::ServerConfig {
            udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            public_host: Some("127.0.0.1".to_owned()),
            control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            metrics_listen: None,
            workers: 1,
            dynamic: unbezel_relay::DynamicConfig::default(),
            default_ttl_secs: 120,
            admin_token: Some("adm_order_test".to_owned()),
            account_tokens: vec![(1, "tok_order_test".to_owned())],
            tls: unbezel_relay::TlsMode::SelfSignedEphemeral {
                sans: vec!["127.0.0.1".to_owned()],
            },
        })
        .await
        .unwrap();
        let real_ep = RelayControlEndpoint {
            control_addr: relay_srv.control_addr().to_string(),
            bearer_token: "tok_order_test".to_owned(),
            tls_sha256_pin: relay_srv.tls_sha256_hex().to_owned(),
        };
        let ((s_l_cur, info_cur), (s_r_cur, _)) = tokio::try_join!(
            node_l.resume_via_public_relay(
                &real_ep,
                remote_peer_fp,
                Some(120),
                false,
                Duration::from_secs(10),
            ),
            node_r.resume_via_public_relay(
                &real_ep,
                local_fp,
                Some(120),
                false,
                Duration::from_secs(10),
            ),
        )
        .unwrap();
        assert!(s_l_cur.connection_path().is_relay());
        let (s_r_late, s_l_late) = tokio::join!(
            node_r.connect_personal(
                node_l.local_addr().unwrap(),
                unbezel_transport::PersonalLink::Resume,
            ),
            node_l.accept()
        );
        let s_r_late = s_r_late.unwrap();
        let s_l_late = s_l_late.unwrap().unwrap();
        actor.handle_internal(InternalMsg::DialFinished {
            dial_gen,
            dial_id: 2,
            fp: remote_fp.clone(),
            manual: true,
            lease_meta: Some((
                info_cur.circuit.id,
                info_cur.expires_in_secs,
                real_ep.clone(),
            )),
            result: Ok(s_l_cur.clone()),
        });
        let mut saw_current_established = false;
        while let Ok(ev) = event_rx.try_recv() {
            if matches!(ev, WanRelayEvent::SessionEstablished { .. }) {
                saw_current_established = true;
            }
        }
        assert!(
            saw_current_established,
            "current replacement dial must emit SessionEstablished"
        );
        assert_eq!(
            actor
                .pending_relay_circuits
                .get(&remote_fp)
                .map(|c| c.circuit_id),
            Some(info_cur.circuit.id),
            "established relayed session must stage its circuit in pending_relay_circuits"
        );
        // Blocker #1 (R2): Neither automatic nor immediate manual dial may start a replacement
        // while the newly established circuit is awaiting Hub confirmation.
        actor.start_outbound_dial(&remote_fp, false);
        actor.start_outbound_dial(&remote_fp, true);
        assert!(
            !actor.in_flight_dials.contains_key(&remote_fp),
            "pending Hub confirmation must block duplicate replacement dials"
        );
        actor.handle_internal(InternalMsg::DialFinished {
            dial_gen,
            dial_id: 1,
            fp: remote_fp.clone(),
            manual: false,
            lease_meta: Some((100, 3600, real_ep)),
            result: Ok(s_l_late.clone()),
        });
        assert!(
            s_l_late.is_closed(),
            "late superseded Ok(session) after current dial finished must be closed"
        );
        assert!(
            event_rx.try_recv().is_err(),
            "late superseded Ok(session) must not emit a second SessionEstablished"
        );
        assert_eq!(
            actor
                .pending_relay_circuits
                .get(&remote_fp)
                .map(|c| c.circuit_id),
            Some(info_cur.circuit.id),
            "late superseded completion must preserve the staged replacement relay circuit"
        );
        assert!(!s_l_cur.is_closed());
        actor.pending_relay_circuits.remove(&remote_fp);
        s_r_cur.close("done");
        s_l_cur.close("done");
        s_r_late.close("done");
        let _ = relay_srv.shutdown().await;

        // 2. Blocker #2: Inbound lease with generation + 1 immediately preempts a <3s outbound dial,
        //    while duplicate circuit_id or lower generation is ignored.
        let now = Instant::now();
        let fresh_outbound = InFlightDial {
            dial_id: 10,
            started_at: now,
            manual: false,
            replace: false,
            rotation: false,
            circuit_id: Some(500),
            generation: Some(1),
            endpoint: None,
            pending_inbound_lease: None,
            abort_handle: None,
        };
        let make_lease = |id: u64, generation: u32| RelayLease {
            circuit: Circuit { id, generation },
            side: 1,
            secret: [0x22; 32],
            udp_addr: "127.0.0.1:44780".parse().unwrap(),
            expires_in_secs: 3600,
            rendezvous_rtt: Duration::from_millis(10),
            peer_observed_ip: None,
        };
        assert!(
            !should_inbound_preempt_dial(&fresh_outbound, &make_lease(500, 1), now),
            "same circuit_id must be deduplicated"
        );
        assert!(
            should_inbound_preempt_dial(&fresh_outbound, &make_lease(501, 2), now),
            "higher generation must immediately preempt <3s outbound dial"
        );
        assert!(
            !should_inbound_preempt_dial(
                &InFlightDial {
                    generation: Some(3),
                    circuit_id: Some(502),
                    ..fresh_outbound
                },
                &make_lease(501, 2),
                now
            ),
            "stale lower generation SSE must be ignored"
        );

        // 3. Blocker #4: P2pUpgradeFinished(Ok) must NOT revoke the active relay circuit or
        //    overwrite connected_paths until MarkPeerConnected confirms Hub installed P2P.
        let relay_path = ConnectionPath::Relay {
            udp_addr: "127.0.0.1:44780".parse().unwrap(),
            circuit_id: 777,
        };
        actor
            .connected_paths
            .insert(remote_fp.clone(), relay_path.clone());
        actor.active_relay_circuits.insert(
            remote_fp.clone(),
            ActiveRelayCircuit {
                circuit_id: 777,
                endpoint: ep.clone(),
                installed_at: now,
                expires_at: now + Duration::from_secs(60),
                ttl_secs: 3600,
                renew_in_flight: false,
                last_renew_attempt: None,
                server_lacks_renew: true,
            },
        );
        let (s_r2, s_l2) = tokio::join!(
            node_r.connect_personal(
                node_l.local_addr().unwrap(),
                unbezel_transport::PersonalLink::Resume,
            ),
            node_l.accept()
        );
        let s_r2 = s_r2.unwrap();
        let s_l2 = s_l2.unwrap().unwrap();
        actor.handle_internal(InternalMsg::P2pUpgradeFinished {
            dial_gen,
            fp: remote_fp.clone(),
            peer_id: remote_dev.id.clone(),
            record: Box::new(P2pAttemptRecord::default()),
            result: Ok(s_l2.clone()),
        });
        assert_eq!(
            actor.connected_paths.get(&remote_fp),
            Some(&relay_path),
            "connected_paths must stay Relay until MarkPeerConnected confirms P2P installation"
        );
        assert!(
            actor.active_relay_circuits.contains_key(&remote_fp),
            "active relay circuit must not be revoked before Hub confirms P2P takeover"
        );

        // 4. Blocker #5: Legacy rotation (`server_lacks_renew = true`) is blocked while peer is
        //    marked busy, and only triggers once busy clears.
        actor.in_flight_dials.clear();
        actor.busy_peers.insert(remote_fp.clone());
        actor.drive_relay_circuit_renewals(now);
        assert!(
            !actor.in_flight_dials.contains_key(&remote_fp),
            "busy mobile peer must never trigger legacy replace=true circuit rotation"
        );
        actor.busy_peers.remove(&remote_fp);
        actor.drive_relay_circuit_renewals(now);
        assert!(
            actor
                .in_flight_dials
                .get(&remote_fp)
                .is_some_and(|d| d.rotation),
            "idle peer near legacy expiry must start rotation once busy clears"
        );
        for (_, dial) in actor.in_flight_dials.drain() {
            if let Some(h) = dial.abort_handle {
                h.abort();
            }
        }

        s_r.close("done");
        s_r2.close("done");
        s_l2.close("done");
        node_l.close("done");
        node_r.close("done");
    }
}
