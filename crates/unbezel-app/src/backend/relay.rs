//! WAN relay presence, on-demand/auto connect, inbound auto-answer, LAN auto-upgrade,
//! connectivity probing, and profile URI import/export for `unbezel-app`.
//!
//! Security invariants:
//! - Only already-paired, non-paused `PersonalSpace` members can connect or auto-answer over WAN.
//! - WAN online peers NEVER enter `discovered` ("附近设备").
//! - `bearer_token` is persisted exclusively in `RelaySecretStore` (`relay-secret.json`, mode 0600)
//!   and is NEVER written to `app-config.json`, UI snapshots, logs, or diagnostic bundles.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use serde_json::json;
use tokio::time;
use unbezel_proto::{
    APP_VERSION, DeviceId, PROTOCOL_VERSION, PeerAccessPolicy, PeerRelation, WanP2pSignal,
};
use unbezel_runtime::{
    CrossingMode, HubCommand, HubPeerSnapshot, P2pAttemptOutcome, P2pAttemptRecord,
    personal::{WorkspaceRelayInput, WorkspaceRelayView},
    wan_relay::{P2P_BUSY_RETRY, is_busy_reject},
};
use unbezel_transport::{
    ConnectionPath, P2pDiscoveryOptions, P2pPathBundle, P2pPunchOptions, P2pV2Secret,
    PeerFingerprint, PeerSession, PersonalLink, PunchRole, PunchStrategy, RelayControlEndpoint,
    RelayDiscoveryCard, RelayLease, RelayPresenceClient, RelayPresenceEvent, RelayPresenceHandle,
    RelayPresencePeer, RelayProbeReport, RelayProfileUri, generate_p2p_punch_token,
    probe_relay_endpoint, rendezvous_pair_via_relay, rendezvous_via_relay, renew_relay_circuit,
    revoke_relay_circuit,
};

use crate::{
    config::{RelaySecretStore, redact_secret},
    state::{RelaySettingsSnapshot, RelayStatusSnapshot, WanPeerState},
};

use super::{BackendState, InternalEvent, PeerCardDto, UiPushEvent};

const RELAY_DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const RELAY_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const RELAY_LEASE_TTL_SECS: u32 = 3600;
const PENDING_VIEWER_TTL: Duration = Duration::from_secs(30);
const P2P_STUN_TIMEOUT: Duration = Duration::from_millis(2500);
const P2P_PUNCH_TIMEOUT: Duration = Duration::from_secs(4);
const P2P_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);
const P2P_PENDING_OFFER_TTL: Duration = Duration::from_secs(8);
const P2P_MAX_FAST_FAILURES: u32 = 3;
/// Long cool-down retry once fast P2P retries are exhausted so network/NAT changes still recover.
const P2P_LONG_RETRY_SECS: u64 = 600;
/// Age after which a manual dial or fresh inbound rendezvous may preempt a stuck in-flight dial.
const RELAY_DIAL_PREEMPT_AGE: Duration = Duration::from_secs(3);
/// Minimum spacing between in-place TTL renewal attempts for the same circuit.
const RELAY_RENEW_RETRY_INTERVAL: Duration = Duration::from_secs(60);
/// Lead time before circuit expiry for idle rotation fallback on legacy relay servers lacking `/v1/renew`.
const RELAY_FALLBACK_ROTATE_LEAD: Duration = Duration::from_secs(180);
/// Short stagger for the higher-fingerprint peer during background auto-dial to avoid simultaneous glare.
const RELAY_SECONDARY_AUTO_DIAL_STAGGER: Duration = Duration::from_secs(3);
/// Maximum wait for a newly established relay circuit to be confirmed by Hub before pruning it.
const PENDING_RELAY_CIRCUIT_TTL: Duration = Duration::from_secs(30);
/// Idle duration before an interactive on-demand WAN session auto-sleeps and releases its relay circuit.
const ON_DEMAND_INTERACTIVE_IDLE_SLEEP: Duration = Duration::from_secs(60);
/// Debounce window before pushing a workspace layout/geometry/roster edit to dormant WAN peers.
const METADATA_SYNC_DEBOUNCE: Duration = Duration::from_millis(1_500);
/// Quiescent idle duration before an outbound silent metadata-sync relay circuit auto-sleeps.
const METADATA_SYNC_IDLE_SLEEP_OUTBOUND: Duration = Duration::from_secs(12);
/// Maximum wait for an outbound metadata-sync dial to confirm activation via `LayoutChanged`.
const METADATA_SYNC_PENDING_TIMEOUT: Duration = Duration::from_secs(15);

/// Redacted wrapper for bearer tokens passed in UI commands so raw secrets never appear in `Debug`.
#[derive(Clone, Default)]
pub(crate) struct SecretRelayToken(pub(crate) String);

impl std::fmt::Debug for SecretRelayToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.trim().is_empty() {
            f.write_str("SecretRelayToken(<empty>)")
        } else {
            f.write_str("SecretRelayToken([REDACTED])")
        }
    }
}

/// Redacted wrapper for `unbezel-relay://...` profile URIs containing an embedded bearer token.
#[derive(Clone, Default)]
pub(crate) struct SecretRelayUri(pub(crate) String);

impl std::fmt::Debug for SecretRelayUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretRelayUri([REDACTED])")
    }
}

pub(super) struct RelayRetry {
    next: Option<time::Instant>,
    failures: u32,
}

pub(super) struct InFlightDial {
    pub(super) dial_id: u64,
    pub(super) started_at: time::Instant,
    pub(super) manual: bool,
    pub(super) silent_metadata_sync: bool,
    pub(super) replace: bool,
    pub(super) rotation: bool,
    pub(super) circuit_id: Option<u64>,
    pub(super) generation: Option<u32>,
    pub(super) endpoint: Option<RelayControlEndpoint>,
    pub(super) pending_inbound_lease: Option<RelayLease>,
    pub(super) abort_handle: Option<tokio::task::AbortHandle>,
}

pub(super) struct ActiveRelayCircuit {
    pub(super) circuit_id: u64,
    pub(super) confirmed_gen: Option<u64>,
    pub(super) endpoint: RelayControlEndpoint,
    pub(super) installed_at: time::Instant,
    pub(super) expires_at: time::Instant,
    pub(super) ttl_secs: u32,
    pub(super) renew_in_flight: bool,
    pub(super) last_renew_attempt: Option<time::Instant>,
    pub(super) server_lacks_renew: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MetadataSyncLease {
    /// Dial finished and `AddPeer` was submitted; awaiting hub `PeerConnected`/`LayoutChanged`
    /// confirmation with the authoritative `generation`.
    PendingActivation { created_at: time::Instant },
    /// Live hub connection confirmed at `generation`, awaiting confirmed delivery + quiescence.
    Active {
        generation: u64,
        settled_at: time::Instant,
        settled_rev: (u64, u64, u64),
    },
}

pub(super) struct PendingP2pOffer {
    pub(super) attempt_id: u64,
    pub(super) peer_id: DeviceId,
    pub(super) bundle: P2pPathBundle,
    pub(super) created_at: time::Instant,
}

/// A direct connection the hub holds until both sides are ready to switch to it.
pub(super) struct PendingHandoff {
    session: PeerSession,
    strategy: PunchStrategy,
}

pub(super) struct RelayState {
    pub(super) secret: RelaySecretStore,
    presence_handle: Option<RelayPresenceHandle>,
    presence_gen: u64,
    presence_connected: bool,
    pub(super) status: RelayStatusSnapshot,
    pub(super) online_fps: HashSet<String>,
    pub(super) wan_peers: HashMap<String, WanPeerState>,
    pub(super) in_flight_dials: HashMap<String, InFlightDial>,
    next_dial_id: u64,
    /// Fingerprints that have previously used a relay circuit during this run, so subsequent
    /// reconnects force `replace = true` even against legacy relay servers.
    pub(super) ever_relayed_fps: HashSet<String>,
    /// Newly established relay circuits awaiting Hub `PeerConnected`/`LayoutChanged` confirmation.
    pub(super) pending_relay_circuits: HashMap<String, ActiveRelayCircuit>,
    /// Active relayed control circuits confirmed in Hub for automatic `/v1/revoke` and `/v1/renew`.
    pub(super) active_relay_circuits: HashMap<String, ActiveRelayCircuit>,
    /// When each currently-online WAN peer became eligible for background auto-dial (used for
    /// secondary-side stagger to eliminate simultaneous glare).
    pub(super) peer_ready_at: HashMap<String, time::Instant>,
    /// Fingerprints currently performing silent idle fallback circuit rotation (suppresses toasts).
    pub(super) silent_rotation_fps: HashSet<String>,
    /// Tracks continuous idle duration for connected WAN peers while `on_demand_only` is enabled,
    /// so post-interactive idle sessions transition into auto-sleep instead of renewing forever.
    pub(super) on_demand_idle_since: HashMap<String, time::Instant>,
    auto_dial_attempts: HashMap<String, RelayRetry>,
    pub(super) lan_upgrade_attempts: HashMap<String, RelayRetry>,
    pending_open_viewer: HashMap<String, (time::Instant, serde_json::Value)>,
    pub(super) last_probe: Option<RelayProbeReport>,
    /// Tracks active peer fingerprints connected via relay (normalized lowercase full hex).
    /// Also synchronized with authoritative `HubPeerSnapshot::connection_path` once available.
    pub(super) relayed_fps: HashSet<String>,
    /// Currently connected personal peers that advertised `WAN_P2P_CAP_PROBE` / v4 `WAN_P2P`.
    /// The value tells whether the connection may be replaced while the peer is in use.
    pub(super) p2p_capable_fps: HashMap<String, bool>,
    p2p_handoffs: HashMap<String, PendingHandoff>,
    /// Fingerprints with an active P2P STUN / UDP hole-punch / QUIC upgrade task in flight.
    pub(super) p2p_in_flight: HashSet<String>,
    /// Initiator sockets waiting for `WanP2pSignal::Answer` from the paired peer.
    pub(super) p2p_pending_offers: HashMap<String, PendingP2pOffer>,
    /// Per-peer P2P upgrade retry/backoff tracker (prevents repeated punching on symmetric NATs).
    pub(super) p2p_attempts: HashMap<String, RelayRetry>,
    next_p2p_attempt_id: u64,
    /// Last observed `PersonalSpace::workspace_revision()` used to detect local or LAN-gossiped changes.
    last_workspace_rev: Option<(u64, u64, u64)>,
    /// Last observed `PersonalSpace::relay_revision()` used to wake dormant WAN peers on relay updates.
    last_relay_rev: Option<u64>,
    workspace_rev_changed_at: time::Instant,
    /// Per-peer (lowercase 64-hex) workspace revision last known synchronized with that peer.
    pub(super) synced_workspace_rev: HashMap<String, (u64, u64, u64)>,
    /// Peers with pending dirty local edits or failed/interrupted metadata syncs that must retry
    /// regardless of the initial `local_fp < remote_fp` tie-break.
    pub(super) dirty_sync_fps: HashSet<String>,
    /// Fingerprints currently performing an outbound silent metadata-sync dial.
    pub(super) metadata_sync_in_flight: HashSet<String>,
    /// Active outbound silent metadata-sync sessions that auto-sleep after idle quiescence.
    pub(super) metadata_sync_sessions: HashMap<String, MetadataSyncLease>,
    /// Inbound `on_demand_only` relay sessions before any active control/stream starts (suppresses noisy toasts).
    pub(super) inbound_on_demand_fps: HashSet<String>,
    /// Fingerprints intentionally put to sleep by metadata sync, scoped to exact connection `generation`.
    pub(super) silent_disconnect_fps: HashMap<String, u64>,
    /// Relay metadata-sync sessions whose shared-table attachment is deferred until promotion so
    /// silent layout syncs never retransmit shared-table history over relay.
    pub(super) deferred_tea_sessions: HashMap<String, PeerSession>,
    /// Unpaired discoverable peers sharing the same relay account/token (strictly separate from
    /// physical LAN `BackendState::discovered` so `lan_addresses_for_fp` never sees fake addresses).
    pub(super) discovered_peers: HashMap<String, PeerCardDto>,
    last_online_peers_meta: Vec<RelayPresencePeer>,
    applied_endpoint: Option<RelayControlEndpoint>,
    applied_enabled_mode: Option<(bool, String)>,
    applied_presence_card: Option<RelayDiscoveryCard>,
    pub(super) in_flight_pair_handshakes: HashSet<String>,
    /// In-memory-only UI draft toggle when a joined user flips "启用跨网连接" before entering
    /// `control_addr` + `tls_sha256_pin` (never persisted to disk).
    pending_ui_enable_draft: bool,
    pending_ui_mode_draft: Option<String>,
}

impl RelayState {
    pub(super) fn load() -> Self {
        let secret = RelaySecretStore::load().unwrap_or_default();
        #[cfg(feature = "verify-stream")]
        let secret = if std::env::var_os("UNBEZEL_HOME").is_some()
            && let Some(path) = std::env::var_os("UNBEZEL_TEST_RELAY_FILE")
        {
            // Read an existing test credential in place. Never persist it to the ephemeral home.
            RelaySecretStore::load_from(std::path::Path::new(&path)).unwrap_or_default()
        } else {
            secret
        };
        Self {
            secret,
            presence_handle: None,
            presence_gen: 0,
            presence_connected: false,
            status: RelayStatusSnapshot::default(),
            online_fps: HashSet::new(),
            wan_peers: HashMap::new(),
            in_flight_dials: HashMap::new(),
            next_dial_id: 1,
            ever_relayed_fps: HashSet::new(),
            pending_relay_circuits: HashMap::new(),
            active_relay_circuits: HashMap::new(),
            peer_ready_at: HashMap::new(),
            silent_rotation_fps: HashSet::new(),
            on_demand_idle_since: HashMap::new(),
            auto_dial_attempts: HashMap::new(),
            lan_upgrade_attempts: HashMap::new(),
            pending_open_viewer: HashMap::new(),
            last_probe: None,
            relayed_fps: HashSet::new(),
            p2p_capable_fps: HashMap::new(),
            p2p_handoffs: HashMap::new(),
            p2p_in_flight: HashSet::new(),
            p2p_pending_offers: HashMap::new(),
            p2p_attempts: HashMap::new(),
            next_p2p_attempt_id: 1,
            last_workspace_rev: None,
            last_relay_rev: None,
            workspace_rev_changed_at: time::Instant::now(),
            synced_workspace_rev: HashMap::new(),
            dirty_sync_fps: HashSet::new(),
            metadata_sync_in_flight: HashSet::new(),
            metadata_sync_sessions: HashMap::new(),
            inbound_on_demand_fps: HashSet::new(),
            silent_disconnect_fps: HashMap::new(),
            deferred_tea_sessions: HashMap::new(),
            discovered_peers: HashMap::new(),
            last_online_peers_meta: Vec::new(),
            applied_endpoint: None,
            applied_enabled_mode: None,
            applied_presence_card: None,
            in_flight_pair_handshakes: HashSet::new(),
            pending_ui_enable_draft: false,
            pending_ui_mode_draft: None,
        }
    }
}

impl BackendState {
    pub(super) fn effective_workspace_relay(&self) -> Option<WorkspaceRelayView> {
        if self.personal.joined() && !self.personal.is_blocked() {
            self.personal.workspace_relay()
        } else {
            None
        }
    }

    /// Returns `true` when pre-join local bootstrap relay credentials may still drive the active
    /// endpoint (either not yet joined, or mid-initial-admission before `RelaySync` settles).
    pub(super) fn use_local_bootstrap_relay(&self) -> bool {
        !self.personal.joined()
            || (!self.personal.is_blocked()
                && self.personal.workspace_relay().is_none()
                && (self.personal.is_initial_relay_sync_pending()
                    || self.in_flight_personal_admissions > 0))
    }

    pub(super) fn effective_relay_enabled(&self) -> bool {
        if self.use_local_bootstrap_relay() {
            self.config.relay.enabled
        } else {
            self.personal
                .workspace_relay()
                .map_or(self.relay.pending_ui_enable_draft, |ws| ws.enabled)
        }
    }

    pub(super) fn effective_relay_mode(&self) -> String {
        if self.use_local_bootstrap_relay() {
            self.config.relay.mode.clone()
        } else {
            self.personal.workspace_relay().map_or_else(
                || {
                    self.relay
                        .pending_ui_mode_draft
                        .clone()
                        .unwrap_or_else(|| "custom".to_owned())
                },
                |ws| ws.mode,
            )
        }
    }

    pub(super) fn effective_relay_control_addr(&self) -> String {
        if self.use_local_bootstrap_relay() {
            self.config.relay.control_addr.clone()
        } else {
            self.personal
                .workspace_relay()
                .map_or_else(String::new, |ws| ws.control_addr)
        }
    }

    pub(super) fn effective_relay_tls_pin(&self) -> String {
        if self.use_local_bootstrap_relay() {
            self.config.relay.tls_sha256_pin.clone()
        } else {
            self.personal
                .workspace_relay()
                .map_or_else(String::new, |ws| ws.tls_sha256_pin)
        }
    }

    pub(super) fn effective_relay_node_name(&self) -> String {
        if self.use_local_bootstrap_relay() {
            self.config.relay.node_name.clone()
        } else {
            self.personal
                .workspace_relay()
                .map_or_else(String::new, |ws| ws.node_name)
        }
    }

    pub(super) fn effective_relay_enable_p2p(&self) -> bool {
        if self.use_local_bootstrap_relay() {
            self.config.relay.enable_p2p
        } else {
            self.personal
                .workspace_relay()
                .map_or(self.config.relay.enable_p2p, |ws| ws.enable_p2p)
        }
    }

    pub(super) fn effective_relay_bearer_token(&self) -> String {
        if self.use_local_bootstrap_relay() {
            self.relay.secret.bearer_token.clone()
        } else {
            self.personal.workspace_relay_secret().unwrap_or_default()
        }
    }

    /// Clears local bootstrap relay endpoint fields and deletes `relay-secret.json` while
    /// preserving machine-local preferences (`on_demand_only`, `auto_upgrade_lan`).
    pub(super) fn purge_local_bootstrap_relay(&mut self) {
        self.relay.pending_ui_enable_draft = false;
        self.relay.pending_ui_mode_draft = None;
        let changed =
            clear_local_bootstrap_relay_fields(&mut self.config.relay, &mut self.relay.secret);
        let _ = self.relay.secret.save();
        if changed {
            let _ = self.persist_config();
        }
    }

    /// Promotes a valid pre-join/upgrade local relay bootstrap configuration into `PersonalSpace`
    /// ONLY after `admit()` has finished exchanging initial `RelaySync` (or on startup when already
    /// joined on disk), and unconditionally consumes & purges the local bootstrap fields + secret
    /// so stale credentials can never overwrite an existing workspace or leak into a future space.
    pub(super) fn finalize_post_admit_bootstrap_relay(&mut self) {
        self.relay.pending_ui_enable_draft = false;
        self.relay.pending_ui_mode_draft = None;
        let outcome = consume_or_promote_bootstrap_relay(
            &self.personal,
            &mut self.config.relay,
            &mut self.relay.secret,
        );
        if outcome.purged_local {
            let _ = self.relay.secret.save();
            let _ = self.persist_config();
        }
        if let Some(ref err) = outcome.error {
            self.push_diag_log(
                "warn",
                "relay",
                &format!("升级保存工作空间中继配置失败，已保留原凭据：{err}"),
            );
        }
        if outcome.promoted {
            self.push_diag_log(
                "ok",
                "relay",
                "已将本机跨网中继节点配置升级为工作空间共享配置，自动同步至所有个人设备",
            );
        }
    }

    pub(super) fn reconcile_relay_if_effective_changed(&mut self) {
        let cur_ep = self.build_relay_endpoint();
        let cur_em = Some((self.effective_relay_enabled(), self.effective_relay_mode()));
        if self.relay.applied_endpoint != cur_ep || self.relay.applied_enabled_mode != cur_em {
            self.reconcile_relay_client();
        }
    }

    pub(super) fn build_relay_discovery_card(&self) -> RelayDiscoveryCard {
        RelayDiscoveryCard {
            device_id: self.local_device.id.as_str().to_owned(),
            name: self.local_device.name.clone(),
            platform: format!("{:?}", self.local_device.platform).to_ascii_lowercase(),
            protocol_version: PROTOCOL_VERSION,
            app_version: APP_VERSION.to_owned(),
            supports_tables: true,
            discoverable: self.listening && !self.effective_require_trusted_pairing(),
        }
    }

    /// Refreshes the SSE presence discovery card in place when visibility or device name changes
    /// without tearing down active or in-flight relay circuits.
    pub(super) fn reconcile_relay_presence_card(&mut self) {
        if self.relay.presence_handle.is_none() {
            return;
        }
        let next_card = self.build_relay_discovery_card();
        if self.relay.applied_presence_card.as_ref() == Some(&next_card) {
            return;
        }
        let Some(endpoint) = self.build_relay_endpoint() else {
            return;
        };
        if let Some(handle) = self.relay.presence_handle.take() {
            handle.stop();
        }
        self.relay.presence_gen = self.relay.presence_gen.saturating_add(1);
        self.relay.presence_connected = false;
        let (handle, mut rx) = RelayPresenceClient::spawn_with_card(
            endpoint,
            self.identity.fingerprint(),
            Some(next_card.clone()),
        );
        self.relay.applied_presence_card = Some(next_card);
        self.relay.presence_handle = Some(handle);
        let presence_gen = self.relay.presence_gen;
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if tx
                    .send(InternalEvent::RelayPresence {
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

    /// Recomputes `self.relay.discovered_peers` from the latest SSE presence metadata, strictly
    /// excluding self and any member already present in `self.personal.devices()` (paired or paused).
    pub(super) fn recompute_relay_discovered_peers_from_cache(&mut self) {
        let local_hex = self.identity.fingerprint().full_hex().to_ascii_lowercase();
        let member_fps: HashSet<String> = if self.personal.is_blocked() {
            HashSet::new()
        } else {
            self.personal
                .devices()
                .into_iter()
                .map(|d| d.fingerprint.trim().to_ascii_lowercase())
                .filter(|fp| !fp.is_empty())
                .collect()
        };
        let mut next: HashMap<String, PeerCardDto> = HashMap::new();
        for entry in &self.relay.last_online_peers_meta {
            let fp_lower = entry.fingerprint.trim().to_ascii_lowercase();
            if fp_lower.len() != 64
                || fp_lower == local_hex
                || member_fps.contains(&fp_lower)
                || self.personal.allows(&fp_lower)
            {
                continue;
            }
            let Some(ref card) = entry.card else {
                continue;
            };
            if !card.discoverable {
                continue;
            }
            let Some(peer_fp) = PeerFingerprint::from_hex(&fp_lower) else {
                continue;
            };
            let short_code = peer_fp.short_code();
            let id = if !card.device_id.trim().is_empty() {
                card.device_id.trim().to_owned()
            } else if !card.name.trim().is_empty() {
                card.name.trim().to_owned()
            } else {
                short_code.clone()
            };
            let name = if card.name.trim().is_empty() {
                id.clone()
            } else {
                card.name.trim().to_owned()
            };
            next.insert(
                fp_lower.clone(),
                PeerCardDto {
                    id,
                    name,
                    platform: card.platform.trim().to_owned(),
                    fingerprint: short_code,
                    addr: String::new(),
                    addrs: Vec::new(),
                    protocol_version: if card.protocol_version > 0 {
                        card.protocol_version
                    } else {
                        PROTOCOL_VERSION
                    },
                    supports_tables: card.supports_tables,
                    app_version: card.app_version.trim().to_owned(),
                    owner_label: String::new(),
                    relay_fingerprint: Some(fp_lower),
                },
            );
        }
        self.relay.discovered_peers = next;
    }

    pub(super) fn relay_settings_snapshot(&self) -> RelaySettingsSnapshot {
        let ws = self.effective_workspace_relay();
        let workspace_synced = ws.is_some();
        let (enabled, mode, control_addr, tls_sha256_pin, node_name, has_token, enable_p2p) =
            if let Some(ws) = ws {
                (
                    ws.enabled,
                    ws.mode,
                    ws.control_addr,
                    ws.tls_sha256_pin,
                    ws.node_name,
                    ws.has_token,
                    ws.enable_p2p,
                )
            } else if self.use_local_bootstrap_relay() {
                (
                    self.config.relay.enabled,
                    self.config.relay.mode.clone(),
                    self.config.relay.control_addr.clone(),
                    self.config.relay.tls_sha256_pin.clone(),
                    self.config.relay.node_name.clone(),
                    self.relay.secret.has_token(),
                    self.config.relay.enable_p2p,
                )
            } else {
                (
                    self.effective_relay_enabled(),
                    self.effective_relay_mode(),
                    String::new(),
                    String::new(),
                    String::new(),
                    false,
                    self.config.relay.enable_p2p,
                )
            };
        RelaySettingsSnapshot {
            enabled,
            mode,
            control_addr,
            tls_sha256_pin,
            node_name,
            has_token,
            on_demand_only: self.config.relay.on_demand_only,
            sync_clipboard_over_wan: self.config.relay.sync_clipboard_over_wan,
            auto_upgrade_lan: self.config.relay.auto_upgrade_lan,
            enable_p2p,
            workspace_synced,
        }
    }

    pub(super) fn build_relay_endpoint(&self) -> Option<RelayControlEndpoint> {
        if !self.use_local_bootstrap_relay() {
            return self.personal.workspace_relay_endpoint();
        }
        if !self.config.relay.enabled || self.config.relay.mode != "custom" {
            return None;
        }
        let addr = self.config.relay.control_addr.trim();
        let pin = self.config.relay.tls_sha256_pin.trim();
        let token = self.relay.secret.bearer_token.trim();
        if !self.config.relay.is_control_addr_valid()
            || !self.config.relay.is_pin_valid()
            || !self.relay.secret.has_token()
        {
            return None;
        }
        Some(RelayControlEndpoint {
            control_addr: addr.to_owned(),
            bearer_token: token.to_owned(),
            tls_sha256_pin: pin.to_ascii_lowercase(),
        })
    }

    pub(super) fn build_relay_endpoint_for_probe(
        &self,
        control_addr: Option<&str>,
        tls_sha256_pin: Option<&str>,
        bearer_token: Option<&str>,
    ) -> Result<RelayControlEndpoint, String> {
        let eff_addr = self.effective_relay_control_addr();
        let addr = control_addr
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(eff_addr.trim());
        if addr.is_empty() || !addr.contains(':') || addr.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(
                "请填写有效的中继控制地址（格式如 host:44781，不能含空白或换行）".to_owned(),
            );
        }
        let eff_pin = self.effective_relay_tls_pin();
        let pin = tls_sha256_pin
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(eff_pin.trim());
        if pin.len() != 64 || !pin.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("TLS 证书 SHA-256 指纹需为 64 位十六进制字符".to_owned());
        }
        let eff_token = self.effective_relay_bearer_token();
        let token = bearer_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(eff_token.trim());
        if token.is_empty() || token.bytes().any(|b| b <= 0x20 || b == 0x7f) {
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

    /// Returns whether a currently connected peer is routed over WAN (either Relay or P2P `DirectWan`).
    pub(super) fn is_connected_peer_wan(&self, peer: &HubPeerSnapshot) -> bool {
        if peer.connection_path.is_wan() {
            return true;
        }
        let fp_lower = peer.fingerprint.trim().to_ascii_lowercase();
        !fp_lower.is_empty() && self.relay.relayed_fps.contains(&fp_lower)
    }

    /// Builds the effective `PeerAccessPolicy` for a Personal Space peer.
    ///
    /// Personal Space peers uniformly follow `auto_sync_clipboard` across LAN, P2P, and Relay
    /// (with automatic clipboard pull capped at 256 KiB over pure relay inside `DeskHubRuntime`).
    #[allow(clippy::unused_self)]
    pub(super) fn build_personal_peer_policy(&self, _via_wan: bool) -> PeerAccessPolicy {
        let mut policy = PeerAccessPolicy::for_relation(PeerRelation::Personal);
        // Signed peers synchronize their own tables on an authenticated stream.
        policy.shared_table = false;
        policy
    }

    /// Resolves effective crossing mode: explicit `slide_screen_peers` and `physical_screen_peers`
    /// take precedence; otherwise WAN peers default to `SlideScreen` (preventing accidental cursor
    /// pushes into an absent remote monitor) and LAN peers default to `Physical`.
    pub(super) fn effective_crossing_mode(
        &self,
        device_id: &str,
        fingerprint: Option<&str>,
        via_wan: bool,
    ) -> CrossingMode {
        if self.config.is_slide_screen_peer(device_id, fingerprint) {
            CrossingMode::SlideScreen
        } else if self.config.is_physical_screen_peer(device_id, fingerprint) {
            CrossingMode::Physical
        } else if via_wan {
            CrossingMode::SlideScreen
        } else {
            CrossingMode::Physical
        }
    }

    /// Re-applies per-peer clipboard policies on all connected personal peers (e.g. after toggling
    /// `sync_clipboard_over_wan`).
    pub(super) fn sync_all_peer_policies(&self) {
        let Some(ref hub) = self.hub_client else {
            return;
        };
        for peer in &self.connected_peers {
            if !peer.connected {
                continue;
            }
            if !self.personal.allows(&peer.fingerprint.to_ascii_lowercase()) {
                continue;
            }
            let via_wan = self.is_connected_peer_wan(peer);
            let policy = self.build_personal_peer_policy(via_wan);
            let _ = hub.set_peer_policy(peer.device.id.clone(), policy);
        }
    }

    /// Synchronizes the live relay control endpoint into `DeskHubRuntime`.
    pub(super) fn sync_hub_relay_endpoint(&self) {
        if let Some(ref hub) = self.hub_client {
            let _ = hub.send(HubCommand::UpdateRelayEndpoint(self.build_relay_endpoint()));
        }
    }

    /// Promotes a silent metadata-sync / on-demand relay session to a full interactive session,
    /// cancelling auto-sleep and attaching any deferred shared-table session immediately.
    pub(super) fn promote_metadata_sync_session(&mut self, fp_lower: &str) {
        let fp = fp_lower.trim().to_ascii_lowercase();
        if fp.is_empty() {
            return;
        }
        self.relay.metadata_sync_in_flight.remove(&fp);
        self.relay.metadata_sync_sessions.remove(&fp);
        self.relay.inbound_on_demand_fps.remove(&fp);
        self.relay.silent_disconnect_fps.remove(&fp);
        if let Some(session) = self.relay.deferred_tea_sessions.remove(&fp)
            && !session.is_closed()
        {
            self.tea.engine.attach(session);
        }
    }

    /// Promotes any silent metadata-sync session associated with `device_id`.
    pub(super) fn promote_metadata_sync_for_device(&mut self, device_id: &str) {
        let fp = self.peer_fingerprints.get(device_id).cloned().or_else(|| {
            self.connected_peers
                .iter()
                .find(|p| p.device.id.as_str() == device_id && !p.fingerprint.trim().is_empty())
                .map(|p| p.fingerprint.clone())
        });
        if let Some(fp) = fp {
            self.promote_metadata_sync_session(&fp);
        }
    }

    /// Records exponential retry backoff after a premature disconnect or failed metadata sync.
    pub(super) fn record_metadata_sync_retry_backoff(&mut self, fp_lower: &str) {
        let entry = self
            .relay
            .auto_dial_attempts
            .entry(fp_lower.to_owned())
            .or_insert(RelayRetry {
                next: None,
                failures: 0,
            });
        let delay = (2_u64 << entry.failures.min(4)).min(30);
        entry.failures = entry.failures.saturating_add(1);
        entry.next = Some(time::Instant::now() + Duration::from_secs(delay));
    }

    /// Returns `true` when the local workspace revision changed within the quiescence window,
    /// indicating an unexpected disconnect may have occurred before a buffered delta was acknowledged.
    pub(super) fn is_workspace_rev_recently_changed(&self) -> bool {
        self.relay.workspace_rev_changed_at.elapsed() < METADATA_SYNC_IDLE_SLEEP_OUTBOUND
    }

    /// Starts, restarts, or stops the background `RelayPresenceClient` to match `self.config.relay`.
    #[allow(clippy::too_many_lines)]
    pub(super) fn reconcile_relay_client(&mut self) {
        if let Some(handle) = self.relay.presence_handle.take() {
            handle.stop();
        }
        self.relay.presence_gen = self.relay.presence_gen.saturating_add(1);
        self.relay.presence_connected = false;
        self.relay.online_fps.clear();
        self.relay.last_online_peers_meta.clear();
        self.relay.discovered_peers.clear();
        self.relay.in_flight_pair_handshakes.clear();
        self.relay.applied_presence_card = None;
        for (_, dial) in self.relay.in_flight_dials.drain() {
            if let Some(handle) = dial.abort_handle {
                handle.abort();
            }
            if let (Some(cid), Some(ep)) = (dial.circuit_id, dial.endpoint) {
                spawn_revoke_relay_circuit(ep, cid);
            }
        }
        for (_, pending) in self.relay.pending_relay_circuits.drain() {
            spawn_revoke_relay_circuit(pending.endpoint, pending.circuit_id);
        }
        let connected_relayed_fps: HashSet<String> = self
            .connected_peers
            .iter()
            .filter(|p| p.connected && p.connection_path.is_relay())
            .map(|p| p.fingerprint.trim().to_ascii_lowercase())
            .filter(|fp| !fp.is_empty())
            .collect();
        let stale_active: Vec<String> = self
            .relay
            .active_relay_circuits
            .keys()
            .filter(|fp| !connected_relayed_fps.contains(*fp))
            .cloned()
            .collect();
        for fp in stale_active {
            if let Some(old) = self.relay.active_relay_circuits.remove(&fp) {
                spawn_revoke_relay_circuit(old.endpoint, old.circuit_id);
            }
        }
        for lease in self.relay.active_relay_circuits.values_mut() {
            lease.renew_in_flight = false;
        }
        self.relay.peer_ready_at.clear();
        self.relay.on_demand_idle_since.clear();
        self.relay.silent_rotation_fps.clear();
        self.relay.auto_dial_attempts.clear();
        self.relay.metadata_sync_in_flight.clear();
        self.relay.metadata_sync_sessions.clear();
        self.relay.inbound_on_demand_fps.clear();
        self.relay.silent_disconnect_fps.clear();
        let deferred: Vec<(String, PeerSession)> =
            self.relay.deferred_tea_sessions.drain().collect();
        let eff_enabled = self.effective_relay_enabled();
        let eff_mode = self.effective_relay_mode();
        let eff_endpoint = self.build_relay_endpoint();
        self.relay.applied_endpoint.clone_from(&eff_endpoint);
        self.relay.applied_enabled_mode = Some((eff_enabled, eff_mode.clone()));
        if eff_enabled && !self.config.relay.on_demand_only {
            for (_, session) in deferred {
                if !session.is_closed() {
                    self.tea.engine.attach(session);
                }
            }
        }
        let connected_fps: HashSet<String> = self
            .connected_peers
            .iter()
            .filter(|p| p.connected)
            .map(|p| p.fingerprint.trim().to_ascii_lowercase())
            .filter(|fp| !fp.is_empty())
            .collect();
        self.relay
            .synced_workspace_rev
            .retain(|fp, _| connected_fps.contains(fp));
        self.relay.dirty_sync_fps.clear();

        self.sync_hub_relay_endpoint();
        self.sync_all_peer_policies();

        if !eff_enabled {
            self.relay.status = RelayStatusSnapshot {
                state: "disabled".to_owned(),
                tls_rtt_ms: None,
                udp_rtt_ms: None,
                error: None,
                online_peer_count: 0,
            };
            self.relay.wan_peers.clear();
            return;
        }

        if eff_mode == "official" {
            self.relay.status = RelayStatusSnapshot {
                state: "unconfigured".to_owned(),
                tls_rtt_ms: None,
                udp_rtt_ms: None,
                error: Some("官方云服务即将开放，请先选择「自建中继节点」".to_owned()),
                online_peer_count: 0,
            };
            self.relay.wan_peers.clear();
            return;
        }

        let Some(endpoint) = eff_endpoint else {
            let eff_addr = self.effective_relay_control_addr();
            let eff_pin = self.effective_relay_tls_pin();
            let pin_ok =
                eff_pin.trim().len() == 64 && eff_pin.trim().bytes().all(|b| b.is_ascii_hexdigit());
            let reason = if eff_addr.trim().is_empty() {
                "请填写中继控制地址（如 host:44781）"
            } else if !pin_ok {
                "TLS 证书 SHA-256 指纹需为 64 位十六进制字符"
            } else {
                "请填写账号访问凭据，或粘贴 unbezel-relay:// 链接一键导入"
            };
            self.relay.status = RelayStatusSnapshot {
                state: "unconfigured".to_owned(),
                tls_rtt_ms: None,
                udp_rtt_ms: None,
                error: Some(reason.to_owned()),
                online_peer_count: 0,
            };
            self.relay.wan_peers.clear();
            return;
        };

        let card = self.build_relay_discovery_card();
        let (handle, mut rx) = RelayPresenceClient::spawn_with_card(
            endpoint,
            self.identity.fingerprint(),
            Some(card.clone()),
        );
        self.relay.applied_presence_card = Some(card);
        self.relay.presence_handle = Some(handle);
        let presence_gen = self.relay.presence_gen;
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if tx
                    .send(InternalEvent::RelayPresence {
                        presence_gen,
                        event,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        self.relay.status = RelayStatusSnapshot {
            state: "connecting".to_owned(),
            tls_rtt_ms: None,
            udp_rtt_ms: None,
            error: None,
            online_peer_count: 0,
        };
        self.relay.wan_peers.clear();
    }

    /// Recomputes `wan_peers` strictly as the intersection of `online_fps` with non-paused local
    /// `PersonalSpace` members. WAN peers NEVER enter `self.discovered`.
    pub(super) fn recompute_wan_peers(&mut self) {
        let allowed_fps: HashSet<String> = if self.personal.is_blocked() || !self.personal.joined()
        {
            HashSet::new()
        } else {
            self.personal
                .devices()
                .into_iter()
                .filter(|d| !d.paused)
                .map(|d| d.fingerprint.trim().to_ascii_lowercase())
                .filter(|fp| !fp.is_empty())
                .collect()
        };

        self.relay
            .in_flight_dials
            .retain(|fp, _| allowed_fps.contains(fp));
        self.relay
            .auto_dial_attempts
            .retain(|fp, _| allowed_fps.contains(fp));
        self.relay
            .pending_open_viewer
            .retain(|fp, _| allowed_fps.contains(fp));

        let mut next: HashMap<String, WanPeerState> = HashMap::new();
        let mut online_personal = 0usize;
        for fp in &allowed_fps {
            let is_online = self.relay.online_fps.contains(fp);
            if is_online {
                online_personal += 1;
            }
            if self
                .relay
                .in_flight_dials
                .get(fp)
                .is_some_and(|d| !d.rotation && !d.silent_metadata_sync)
                && !self.relay.metadata_sync_in_flight.contains(fp)
            {
                next.insert(
                    fp.clone(),
                    WanPeerState {
                        status: "connecting".to_owned(),
                        detail: None,
                    },
                );
            } else if is_online {
                if let Some(prev) = self.relay.wan_peers.get(fp)
                    && prev.status == "failed"
                {
                    next.insert(fp.clone(), prev.clone());
                } else {
                    next.insert(
                        fp.clone(),
                        WanPeerState {
                            status: "reachable".to_owned(),
                            detail: None,
                        },
                    );
                }
            }
        }
        self.relay.wan_peers = next;
        self.relay.status.online_peer_count = online_personal;
    }

    pub(super) fn clear_relay_transient_state(&mut self) {
        for (_, dial) in self.relay.in_flight_dials.drain() {
            if let Some(handle) = dial.abort_handle {
                handle.abort();
            }
            if let (Some(cid), Some(ep)) = (dial.circuit_id, dial.endpoint) {
                spawn_revoke_relay_circuit(ep, cid);
            }
        }
        for (_, pending) in self.relay.pending_relay_circuits.drain() {
            spawn_revoke_relay_circuit(pending.endpoint, pending.circuit_id);
        }
        for (_, active) in self.relay.active_relay_circuits.drain() {
            spawn_revoke_relay_circuit(active.endpoint, active.circuit_id);
        }
        self.relay.peer_ready_at.clear();
        self.relay.on_demand_idle_since.clear();
        self.relay.silent_rotation_fps.clear();
        self.relay.auto_dial_attempts.clear();
        self.relay.lan_upgrade_attempts.clear();
        self.relay.pending_open_viewer.clear();
        self.relay.relayed_fps.clear();
        self.relay.p2p_capable_fps.clear();
        self.relay.p2p_handoffs.clear();
        self.relay.p2p_in_flight.clear();
        self.relay.p2p_pending_offers.clear();
        self.relay.p2p_attempts.clear();
        self.relay.metadata_sync_in_flight.clear();
        self.relay.metadata_sync_sessions.clear();
        self.relay.inbound_on_demand_fps.clear();
        self.relay.silent_disconnect_fps.clear();
        self.relay.deferred_tea_sessions.clear();
        self.relay.synced_workspace_rev.clear();
        self.relay.dirty_sync_fps.clear();
        self.relay.in_flight_pair_handshakes.clear();
        self.recompute_wan_peers();
    }

    pub(super) fn is_peer_connected_by_fp(&self, fp_lower: &str) -> bool {
        self.connected_peers
            .iter()
            .any(|p| p.connected && p.fingerprint.eq_ignore_ascii_case(fp_lower))
    }

    pub(super) fn is_peer_connected_direct_lan(&self, fp_lower: &str) -> bool {
        self.connected_peers.iter().any(|p| {
            p.connected
                && p.fingerprint.eq_ignore_ascii_case(fp_lower)
                && !self.is_connected_peer_wan(p)
        })
    }

    fn lan_addresses_for_fp(&self, fp_lower: &str) -> Option<Vec<String>> {
        let short = PeerFingerprint::from_hex(fp_lower)?.short_code();
        for card in self.discovered.values() {
            if card.fingerprint.eq_ignore_ascii_case(&short) {
                let mut addrs = vec![card.addr.clone()];
                addrs.extend(card.addrs.iter().filter(|a| **a != card.addr).cloned());
                if !addrs.is_empty() {
                    return Some(addrs);
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_lines)]
    pub(super) async fn handle_relay_presence_event(
        &mut self,
        presence_gen: u64,
        event: RelayPresenceEvent,
    ) {
        if presence_gen != self.relay.presence_gen {
            return;
        }
        match event {
            RelayPresenceEvent::Connected { tls_rtt } => {
                let rtt_ms = tls_rtt.as_secs_f64() * 1000.0;
                self.relay.presence_connected = true;
                "ready".clone_into(&mut self.relay.status.state);
                self.relay.status.tls_rtt_ms = Some(rtt_ms);
                self.relay.status.error = None;
                // Reconnecting presence (e.g. after sleep/wake or network switch) clears old P2P
                // backoffs so persistent peers immediately re-attempt direct P2P upgrade.
                self.relay.p2p_attempts.clear();
                self.push_diag_log(
                    "ok",
                    "relay",
                    &format!("跨网中继节点已连接（TLS {rtt_ms:.1} ms）"),
                );
                self.push_state();
            }
            RelayPresenceEvent::OnlinePeers(fps) => {
                let local_hex = self.identity.fingerprint().full_hex();
                let now = time::Instant::now();
                self.relay.online_fps = fps
                    .into_iter()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| s.len() == 64 && !s.eq_ignore_ascii_case(&local_hex))
                    .collect();
                self.relay.last_online_peers_meta = self
                    .relay
                    .presence_handle
                    .as_ref()
                    .map_or_else(Vec::new, RelayPresenceHandle::online_peers_meta);
                self.recompute_relay_discovered_peers_from_cache();
                self.relay
                    .peer_ready_at
                    .retain(|fp, _| self.relay.online_fps.contains(fp));
                for fp in &self.relay.online_fps {
                    self.relay.peer_ready_at.entry(fp.clone()).or_insert(now);
                }
                let connected_fps: HashSet<String> = self
                    .connected_peers
                    .iter()
                    .filter(|p| p.connected)
                    .map(|p| p.fingerprint.trim().to_ascii_lowercase())
                    .filter(|fp| !fp.is_empty())
                    .collect();
                // Peers that went offline may have edited their layout locally; re-align once
                // when they return to presence.
                self.relay.synced_workspace_rev.retain(|fp, _| {
                    self.relay.online_fps.contains(fp) || connected_fps.contains(fp)
                });
                self.relay
                    .dirty_sync_fps
                    .retain(|fp| self.relay.online_fps.contains(fp) || connected_fps.contains(fp));
                self.recompute_wan_peers();
                self.push_state();
            }
            RelayPresenceEvent::IncomingRendezvous {
                peer_fp,
                purpose,
                lease,
            } => {
                if !self.effective_relay_enabled() || self.reconnect_paused {
                    return;
                }
                if purpose == "pair" {
                    self.handle_inbound_relay_pair_rendezvous(peer_fp, lease)
                        .await;
                    return;
                }
                if purpose != "control" {
                    return;
                }
                let fp_lower = peer_fp.trim().to_ascii_lowercase();
                if self.personal.is_blocked() || !self.personal.allows(&fp_lower) {
                    self.push_diag_log(
                        "warn",
                        "relay",
                        "已拦截非个人空间或已暂停设备的跨网连接通知",
                    );
                    return;
                }
                let not_paused = self
                    .personal
                    .devices()
                    .into_iter()
                    .any(|d| !d.paused && d.fingerprint.eq_ignore_ascii_case(&fp_lower));
                if !not_paused {
                    return;
                }
                if self.is_peer_connected_direct_lan(&fp_lower) {
                    return;
                }
                if self
                    .relay
                    .active_relay_circuits
                    .get(&fp_lower)
                    .is_some_and(|c| c.circuit_id == lease.circuit.id)
                    || self
                        .relay
                        .pending_relay_circuits
                        .get(&fp_lower)
                        .is_some_and(|c| c.circuit_id == lease.circuit.id)
                {
                    return;
                }
                let now = time::Instant::now();
                if let Some(existing) = self.relay.in_flight_dials.get_mut(&fp_lower) {
                    if existing.circuit_id == Some(lease.circuit.id) {
                        return;
                    }
                    if existing.circuit_id.is_none()
                        && now.saturating_duration_since(existing.started_at)
                            < RELAY_DIAL_PREEMPT_AGE
                    {
                        let should_store = existing
                            .pending_inbound_lease
                            .as_ref()
                            .is_none_or(|prev| prev.circuit.generation <= lease.circuit.generation);
                        if should_store {
                            existing.pending_inbound_lease = Some(lease);
                        }
                        return;
                    }
                    if !should_inbound_preempt_relay_dial(
                        existing,
                        lease.circuit.id,
                        lease.circuit.generation,
                        now,
                    ) {
                        return;
                    }
                    if existing.silent_metadata_sync {
                        self.relay.metadata_sync_in_flight.remove(&fp_lower);
                    }
                }
                if !self.platform_ready {
                    self.try_init_platform().await;
                }
                if self.hub_client.is_none() {
                    return;
                }
                self.spawn_inbound_relay_lease_dial(fp_lower, lease);
            }
            RelayPresenceEvent::Disconnected(reason) => {
                let safe = redact_secret(&reason, &self.effective_relay_bearer_token());
                let lower = safe.to_ascii_lowercase();
                let (state, friendly) = if lower.contains("401")
                    || lower.contains("403")
                    || lower.contains("unauthorized")
                    || lower.contains("forbidden")
                {
                    (
                        "auth_failed",
                        "账号认证失败（HTTP 401/403），请检查访问凭据".to_owned(),
                    )
                } else if lower.contains("udp") {
                    ("udp_blocked", format!("UDP 路径受阻：{safe}"))
                } else if lower.contains("badsignature")
                    || lower.contains("certificate")
                    || lower.contains("pin")
                {
                    (
                        "error",
                        "TLS 证书指纹校验未通过，请核对 64 位 SHA-256 指纹".to_owned(),
                    )
                } else {
                    ("error", format!("与中继节点断开，正在重连…（{safe}）"))
                };
                self.relay.presence_connected = false;
                state.clone_into(&mut self.relay.status.state);
                self.relay.status.tls_rtt_ms = None;
                self.relay.status.error = Some(friendly.clone());
                self.relay.online_fps.clear();
                self.relay.last_online_peers_meta.clear();
                self.relay.discovered_peers.clear();
                self.relay.peer_ready_at.clear();
                let connected_fps: HashSet<String> = self
                    .connected_peers
                    .iter()
                    .filter(|p| p.connected)
                    .map(|p| p.fingerprint.trim().to_ascii_lowercase())
                    .filter(|fp| !fp.is_empty())
                    .collect();
                self.relay
                    .synced_workspace_rev
                    .retain(|fp, _| connected_fps.contains(fp));
                self.recompute_wan_peers();
                self.push_diag_log("warn", "relay", &friendly);
                self.push_state();
            }
        }
    }

    pub(super) fn cancel_pending_viewer(&mut self, target: Option<&str>) {
        self.relay.pending_open_viewer.retain(|fp, (_, opts)| {
            target.is_some_and(|id| {
                opts["device_id"].as_str() != Some(id)
                    && !self.connected_peers.iter().any(|p| {
                        p.device.id.as_str() == id && p.fingerprint.eq_ignore_ascii_case(fp)
                    })
            })
        });
    }

    fn fail_pending_viewer(&mut self, opts: Option<&serde_json::Value>, reason: &str) {
        if let Some(id) = opts.and_then(|v| v["device_id"].as_str())
            && let Some(rec) = self.usp_stream_stats.get_mut(id)
        {
            rec.on_stopped(0, 0, Some(reason.to_owned()), true, super::now_epoch_ms());
        }
    }

    fn expire_pending_viewers(&mut self, now: time::Instant) {
        let stats = &mut self.usp_stream_stats;
        self.relay.pending_open_viewer.retain(|_, (ts, opts)| {
            if now.saturating_duration_since(*ts) <= PENDING_VIEWER_TTL {
                return true;
            }
            if let Some(id) = opts["device_id"].as_str()
                && let Some(rec) = stats.get_mut(id)
            {
                rec.on_stopped(
                    0,
                    0,
                    Some("relay dial timed out".into()),
                    true,
                    super::now_epoch_ms(),
                );
            }
            false
        });
    }

    #[allow(clippy::too_many_lines)]
    pub(super) async fn connect_peer_via_relay(
        &mut self,
        fingerprint: String,
        open_viewer: Option<serde_json::Value>,
        manual: bool,
    ) {
        self.connect_peer_via_relay_inner(fingerprint, open_viewer, manual, false)
            .await;
    }

    #[allow(clippy::too_many_lines)]
    async fn connect_peer_via_relay_inner(
        &mut self,
        fingerprint: String,
        open_viewer: Option<serde_json::Value>,
        manual: bool,
        silent_metadata_sync: bool,
    ) {
        let fp_lower = fingerprint.trim().to_ascii_lowercase();
        if fp_lower.is_empty() {
            self.fail_pending_viewer(open_viewer.as_ref(), "invalid fingerprint");
            return;
        }
        if !silent_metadata_sync {
            // User-triggered or persistent session always promotes any background metadata sync.
            self.promote_metadata_sync_session(&fp_lower);
        }
        if self.personal.is_blocked() || !self.personal.allows(&fp_lower) {
            self.fail_pending_viewer(open_viewer.as_ref(), "user_denied: device not allowed");
            if manual {
                self.push_toast(
                    "warn",
                    "无法跨网连接",
                    "该设备未在有效个人空间名册中或已暂停。",
                    None,
                );
            }
            return;
        }
        let not_paused = self
            .personal
            .devices()
            .into_iter()
            .any(|d| !d.paused && d.fingerprint.eq_ignore_ascii_case(&fp_lower));
        if !not_paused {
            self.fail_pending_viewer(open_viewer.as_ref(), "user_denied: device paused");
            if manual {
                self.push_toast("warn", "设备已暂停", "请先恢复该设备后再连接。", None);
            }
            return;
        }

        // If already connected, immediately open the remote viewer if requested.
        if let Some(peer) = self
            .connected_peers
            .iter()
            .find(|p| p.connected && p.fingerprint.eq_ignore_ascii_case(&fp_lower))
        {
            if let Some(mut opts) = open_viewer {
                opts["device_id"] = json!(peer.device.id.as_str());
                self.push_event("open_remote_viewer", &opts);
            }
            return;
        }

        let Some(endpoint) = self.build_relay_endpoint() else {
            self.fail_pending_viewer(open_viewer.as_ref(), "relay disabled");
            if manual {
                self.push_toast(
                    "warn",
                    "跨网连接未就绪",
                    "请先在「设置 → 跨网连接」完成节点配置并开启服务。",
                    Some("relay"),
                );
            }
            return;
        };
        let Some(expected_fp) = PeerFingerprint::from_hex(&fp_lower) else {
            self.fail_pending_viewer(open_viewer.as_ref(), "invalid fingerprint");
            if manual {
                self.push_toast("error", "设备指纹无效", "无法识别目标设备指纹。", None);
            }
            return;
        };

        if !self.platform_ready {
            self.try_init_platform().await;
        }
        if self.hub_client.is_none() {
            self.fail_pending_viewer(open_viewer.as_ref(), "desktop engine unavailable");
            if manual {
                self.push_toast(
                    "warn",
                    "桌面引擎尚未就绪",
                    "请先完成系统权限授权后再连接远端设备。",
                    Some("perms"),
                );
            }
            return;
        }

        if let Some(opts) = open_viewer {
            self.relay
                .pending_open_viewer
                .insert(fp_lower.clone(), (time::Instant::now(), opts));
        }
        // Do not overwrite or revoke a just-succeeded relay circuit still awaiting Hub
        // `PeerConnected` / `LayoutChanged` confirmation.
        if let Some(pending) = self.relay.pending_relay_circuits.get(&fp_lower)
            && (!manual || pending.installed_at.elapsed() < RELAY_DIAL_PREEMPT_AGE)
        {
            if !silent_metadata_sync {
                self.relay.wan_peers.insert(
                    fp_lower,
                    WanPeerState {
                        status: "connecting".to_owned(),
                        detail: None,
                    },
                );
                self.push_state();
            }
            return;
        }
        if let Some(existing) = self.relay.in_flight_dials.get(&fp_lower) {
            if !should_preempt_outbound_dial(manual, existing, time::Instant::now()) {
                if !silent_metadata_sync {
                    self.relay.wan_peers.insert(
                        fp_lower,
                        WanPeerState {
                            status: "connecting".to_owned(),
                            detail: None,
                        },
                    );
                    self.push_state();
                }
                return;
            }
            self.push_diag_log(
                "info",
                "relay",
                "检测到新的主动连接请求，正在抢占旧的跨网拨号并强制重建中继电路…",
            );
        }

        self.trust_store.sync_approved_codes(self.approved_codes());
        let node = match self.ensure_relay_node() {
            Ok(node) => node,
            Err(err) => {
                if let Some((_, opts)) = self.relay.pending_open_viewer.remove(&fp_lower) {
                    self.fail_pending_viewer(Some(&opts), &err);
                }
                if manual {
                    self.push_toast("error", "无法发起跨网连接", &err, None);
                }
                return;
            }
        };

        let had_prior_failure = self
            .relay
            .auto_dial_attempts
            .get(&fp_lower)
            .is_some_and(|r| r.failures > 0);
        // Force a fresh circuit on manual clicks, retries after prior failures, or peers that
        // previously used a relay circuit during this run (guards against legacy relay servers
        // reusing a spent replay window).
        let replace = should_replace_relay_circuit(
            manual,
            had_prior_failure,
            self.relay.ever_relayed_fps.contains(&fp_lower),
        );
        let dial_id = self.allocate_relay_dial_id();
        let space = self.personal.clone();
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let session_gen = self.session_gen;
        let secret_token = self.effective_relay_bearer_token();
        let local_fp = self.identity.fingerprint();
        let ep_for_meta = endpoint.clone();
        let ep_for_dial = endpoint.clone();
        let fp_task = fp_lower.clone();

        let handle = tokio::spawn(async move {
            let outcome = async {
                let ttl_secs = RELAY_LEASE_TTL_SECS;
                #[cfg(feature = "verify-stream")]
                let ttl_secs = unbezel_runtime::verify_stream::lease_secs().unwrap_or(ttl_secs);
                let lease =
                    rendezvous_via_relay(&endpoint, local_fp, expected_fp, Some(ttl_secs), replace)
                        .await
                        .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
                let allocated_cid = lease.circuit.id;
                let _ = tx.send(InternalEvent::RelayDialLeaseAllocated {
                    session_gen,
                    dial_id,
                    fp: fp_task.clone(),
                    circuit_id: allocated_cid,
                    generation: lease.circuit.generation,
                });
                let res = async {
                    let (session, info) = node
                        .resume_via_relay_lease(&lease, expected_fp, RELAY_DIAL_TIMEOUT)
                        .await
                        .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
                    #[cfg(feature = "verify-stream")]
                    unbezel_runtime::verify_stream::record_control(info.circuit.id);
                    let lease_meta = (info.circuit.id, info.expires_in_secs, ep_for_meta);
                    if session.remote_device().id == device.id {
                        session.close("duplicate device name");
                        return Err("两台设备同名，请先修改其中一台的设备名".into());
                    }
                    space.admit(&session, &device).await?;
                    Ok((session, lease_meta))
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
            let _ = tx.send(InternalEvent::RelayDialFinished {
                session_gen,
                dial_id,
                fp: fp_task,
                manual,
                lease_meta,
                result,
            });
        });
        if let Some(prev) = self.relay.in_flight_dials.insert(
            fp_lower.clone(),
            InFlightDial {
                dial_id,
                started_at: time::Instant::now(),
                manual,
                silent_metadata_sync,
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
        if silent_metadata_sync {
            self.relay.metadata_sync_in_flight.insert(fp_lower);
            self.push_diag_log(
                "info",
                "relay",
                "检测到工作空间状态更新，正在后台静默同步布局与设备几何…",
            );
        } else {
            self.relay.wan_peers.insert(
                fp_lower,
                WanPeerState {
                    status: "connecting".to_owned(),
                    detail: None,
                },
            );
            self.push_state();
        }
    }

    pub(super) fn spawn_inbound_relay_lease_dial(&mut self, fp_lower: String, lease: RelayLease) {
        let Some(expected_fp) = PeerFingerprint::from_hex(&fp_lower) else {
            return;
        };
        self.trust_store.sync_approved_codes(self.approved_codes());
        let node = match self.ensure_relay_node() {
            Ok(node) => node,
            Err(err) => {
                self.push_diag_log("warn", "relay", &format!("应答跨网连接失败：{err}"));
                return;
            }
        };
        let dial_id = self.allocate_relay_dial_id();
        let circuit_id = lease.circuit.id;
        let generation = lease.circuit.generation;
        let space = self.personal.clone();
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let session_gen = self.session_gen;
        let secret_token = self.effective_relay_bearer_token();
        let ep_opt = self.build_relay_endpoint();
        let lease_meta = ep_opt
            .clone()
            .map(|ep| (lease.circuit.id, lease.expires_in_secs, ep));
        let ep_for_dial = ep_opt;
        let fp_task = fp_lower.clone();
        let handle = tokio::spawn(async move {
            let result = async {
                let (session, _info) = node
                    .resume_via_relay_lease(&lease, expected_fp, RELAY_DIAL_TIMEOUT)
                    .await
                    .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
                if session.remote_device().id == device.id {
                    session.close("duplicate device name");
                    return Err("两台设备同名，请先修改其中一台的设备名".into());
                }
                space.admit(&session, &device).await?;
                Ok(session)
            }
            .await;
            let _ = tx.send(InternalEvent::RelayDialFinished {
                session_gen,
                dial_id,
                fp: fp_task,
                manual: false,
                lease_meta,
                result,
            });
        });
        if let Some(prev) = self.relay.in_flight_dials.insert(
            fp_lower.clone(),
            InFlightDial {
                dial_id,
                started_at: time::Instant::now(),
                manual: false,
                silent_metadata_sync: false,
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
        if self.config.relay.on_demand_only {
            self.relay.inbound_on_demand_fps.insert(fp_lower);
        } else if !self.is_peer_connected_by_fp(&fp_lower) {
            self.relay.wan_peers.insert(
                fp_lower,
                WanPeerState {
                    status: "connecting".to_owned(),
                    detail: None,
                },
            );
        }
        self.push_state();
    }

    pub(super) fn handle_relay_dial_lease_allocated(
        &mut self,
        session_gen: u64,
        dial_id: u64,
        fp: &str,
        circuit_id: u64,
        generation: u32,
    ) {
        if session_gen != self.session_gen {
            return;
        }
        let fp_lower = fp.trim().to_ascii_lowercase();
        let buffered_winner = {
            let Some(cur) = self.relay.in_flight_dials.get_mut(&fp_lower) else {
                return;
            };
            if cur.dial_id != dial_id {
                return;
            }
            cur.circuit_id = Some(circuit_id);
            cur.generation = Some(generation);
            cur.pending_inbound_lease.take().filter(|inbound| {
                should_inbound_preempt_relay_dial(
                    cur,
                    inbound.circuit.id,
                    inbound.circuit.generation,
                    time::Instant::now(),
                )
            })
        };
        if let Some(inbound_lease) = buffered_winner {
            self.spawn_inbound_relay_lease_dial(fp_lower, inbound_lease);
        }
    }

    pub(super) fn finish_relay_dial_error(&mut self, fp: &str, manual: bool, err: &str) {
        self.relay.in_flight_dials.remove(fp);
        self.relay.silent_rotation_fps.remove(fp);
        let was_silent_sync = self.relay.metadata_sync_in_flight.remove(fp);
        self.relay.metadata_sync_sessions.remove(fp);
        self.relay.deferred_tea_sessions.remove(fp);
        self.relay.inbound_on_demand_fps.remove(fp);
        // Preserve the last confirmed revision instead of dropping back to `None` (which would
        // disable retries on the higher-fingerprint peer), and mark dirty for backoff retry.
        let cur_rev = self.personal.workspace_revision();
        if self.relay.synced_workspace_rev.get(fp) == Some(&cur_rev) {
            self.relay.synced_workspace_rev.remove(fp);
        }
        if was_silent_sync {
            self.relay.dirty_sync_fps.insert(fp.to_owned());
        }
        let pending = self.relay.pending_open_viewer.remove(fp);
        let safe = redact_secret(err, &self.effective_relay_bearer_token());
        let friendly = format_relay_error(&safe);
        if let Some((_, opts)) = &pending
            && let Some(target) = opts["device_id"].as_str()
            && let Some(rec) = self.usp_stream_stats.get_mut(target)
        {
            rec.on_stopped(0, 0, Some(friendly.clone()), true, super::now_epoch_ms());
        }

        let entry = self
            .relay
            .auto_dial_attempts
            .entry(fp.to_owned())
            .or_insert(RelayRetry {
                next: None,
                failures: 0,
            });
        let delay = (2_u64 << entry.failures.min(4)).min(30);
        entry.failures = entry.failures.saturating_add(1);
        entry.next = Some(time::Instant::now() + Duration::from_secs(delay));

        if was_silent_sync && !manual && pending.is_none() {
            if self.relay.online_fps.contains(fp) {
                self.relay.wan_peers.insert(
                    fp.to_owned(),
                    WanPeerState {
                        status: "reachable".to_owned(),
                        detail: None,
                    },
                );
            }
            self.push_diag_log(
                "info",
                "relay",
                &format!("后台静默同步未接通（将按退避策略重试）：{friendly}"),
            );
            return;
        }

        self.relay.wan_peers.insert(
            fp.to_owned(),
            WanPeerState {
                status: "failed".to_owned(),
                detail: Some(friendly.clone()),
            },
        );
        self.push_diag_log("warn", "relay", &format!("跨网连接失败：{friendly}"));
        if manual {
            self.push_toast("error", "跨网连接失败", &friendly, None);
        }
        self.push_state();
    }

    pub(super) fn finish_relay_dial_success(
        &mut self,
        fp: &str,
        lease_meta: Option<(u64, u32, RelayControlEndpoint)>,
    ) {
        self.relay.in_flight_dials.remove(fp);
        self.relay.auto_dial_attempts.remove(fp);
        self.relay.relayed_fps.insert(fp.to_owned());
        self.relay.ever_relayed_fps.insert(fp.to_owned());
        // Stage the newly allocated circuit in `pending_relay_circuits` until Hub confirms
        // installation via `PeerConnected` / `LayoutChanged` so queued notifications from other
        // peers or earlier generations can never revoke the new circuit.
        if let Some((circuit_id, ttl_secs, endpoint)) = lease_meta {
            let now = time::Instant::now();
            self.relay.pending_relay_circuits.insert(
                fp.to_owned(),
                ActiveRelayCircuit {
                    circuit_id,
                    confirmed_gen: None,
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
        let was_silent_sync = self.relay.metadata_sync_in_flight.remove(fp);
        let is_inbound_on_demand = self.relay.inbound_on_demand_fps.contains(fp);
        // Never mark `synced_workspace_rev` optimistically on dial success: `drive_relay` only
        // advances it once `PersonalSpace::follow` confirms remote ingest acknowledgement.
        if was_silent_sync && self.config.relay.on_demand_only && !self.is_fp_user_busy(fp, None) {
            self.relay.metadata_sync_sessions.insert(
                fp.to_owned(),
                MetadataSyncLease::PendingActivation {
                    created_at: time::Instant::now(),
                },
            );
        } else if is_inbound_on_demand
            && self.config.relay.on_demand_only
            && !self.is_fp_user_busy(fp, None)
        {
            // Retain `inbound_on_demand_fps` until interactive activity or LAN upgrade so
            // background sync circuits stay quiet and never trigger persistent P2P upgrades.
        } else {
            self.promote_metadata_sync_session(fp);
        }
        if let Some(entry) = self.relay.wan_peers.get_mut(fp) {
            "reachable".clone_into(&mut entry.status);
            entry.detail = None;
        }
    }

    pub(super) fn is_fp_user_busy(&self, fp_lower: &str, peer_id: Option<&str>) -> bool {
        if self.relay.pending_open_viewer.contains_key(fp_lower)
            || self.pending_wan_slide.contains_key(fp_lower)
            || self.pending_wan_files.contains_key(fp_lower)
        {
            return true;
        }
        let Some(pid) = peer_id else {
            return false;
        };
        if self.active_focus == pid {
            return true;
        }
        if self.controlled_by.as_ref().is_some_and(|c| {
            c.peer_id == pid || c.all_viewer_ids.iter().any(|viewer| viewer == pid)
        }) {
            return true;
        }
        if self.active_file_sends.get(pid).is_some_and(|&n| n > 0) {
            return true;
        }
        if self.parked_shelf.iter().any(|item| {
            item.source == pid && matches!(item.status.as_str(), "pending" | "receiving")
        }) {
            return true;
        }
        if self
            .usp_stream_stats
            .get(pid)
            .is_some_and(|r| matches!(r.state.as_str(), "active" | "starting" | "reconnecting"))
        {
            return true;
        }
        self.slide_stacks
            .values()
            .any(|stack| stack.iter().any(|id| id == pid))
    }

    /// Emits `open_remote_viewer` for any newly connected peer that had a 1-click viewer request.
    pub(super) fn flush_pending_open_viewer(&mut self) {
        if self.relay.pending_open_viewer.is_empty() {
            return;
        }
        let now = time::Instant::now();
        self.expire_pending_viewers(now);
        let mut to_open = Vec::new();
        for peer in &self.connected_peers {
            if !peer.connected {
                continue;
            }
            let fp_lower = peer.fingerprint.trim().to_ascii_lowercase();
            if let Some((_, mut opts)) = self.relay.pending_open_viewer.remove(&fp_lower) {
                opts["device_id"] = json!(peer.device.id.as_str());
                to_open.push(opts);
            }
        }
        for opts in to_open {
            self.push_event("open_remote_viewer", &opts);
        }
    }

    /// Periodic relay scheduler (called every 500ms from `reconnect_tick`):
    /// 1. Expires stale 1-click viewer requests.
    /// 2. Auto-connects reachable WAN members when `!config.relay.on_demand_only`.
    /// 3. Seamlessly upgrades relayed peers back to direct LAN when `config.relay.auto_upgrade_lan`
    ///    is enabled, the peer is discovered on LAN, and no active input focus is held on it.
    #[allow(clippy::too_many_lines)]
    pub(super) async fn drive_relay(&mut self) {
        let now = time::Instant::now();
        self.expire_pending_viewers(now);

        if self.reconnect_paused
            || self.hub_client.is_none()
            || !self.personal.joined()
            || self.personal.is_blocked()
        {
            return;
        }

        // 0. Track workspace revision (roster + 2D layout + signed display geometry + relay), keep
        //    `synced_workspace_rev` fresh for connected peers, promote active sessions, and
        //    auto-sleep quiescent outbound metadata-sync circuits.
        let current_rev = self.personal.workspace_revision();
        let current_relay_rev = self.personal.relay_revision();
        match self.relay.last_workspace_rev {
            None => {
                self.relay.last_workspace_rev = Some(current_rev);
            }
            Some(prev) if prev != current_rev => {
                self.relay.last_workspace_rev = Some(current_rev);
                self.relay.workspace_rev_changed_at = now;
                for fp in &self.relay.online_fps {
                    if self.relay.synced_workspace_rev.get(fp) != Some(&current_rev) {
                        self.relay.dirty_sync_fps.insert(fp.clone());
                    }
                }
            }
            Some(_) => {}
        }
        match self.relay.last_relay_rev {
            None => {
                self.relay.last_relay_rev = Some(current_relay_rev);
            }
            Some(prev) if prev != current_relay_rev => {
                self.relay.last_relay_rev = Some(current_relay_rev);
                self.relay.workspace_rev_changed_at = now;
                for fp in &self.relay.online_fps {
                    if !self.is_peer_connected_by_fp(fp) {
                        self.relay.synced_workspace_rev.remove(fp);
                        self.relay.dirty_sync_fps.insert(fp.clone());
                    }
                }
            }
            Some(_) => {}
        }

        let mut connected_info: HashMap<String, (DeviceId, u64, bool)> = HashMap::new();
        for peer in &self.connected_peers {
            if !peer.connected {
                continue;
            }
            let fp_lower = peer.fingerprint.trim().to_ascii_lowercase();
            if fp_lower.is_empty() {
                continue;
            }
            // Only advance `synced_workspace_rev` once `PersonalSpace::follow` has received remote
            // ingest acknowledgement (or legacy publication confirmation) for `current_rev`.
            if self.personal.peer_published_revision(&fp_lower) == Some(current_rev) {
                self.relay
                    .synced_workspace_rev
                    .insert(fp_lower.clone(), current_rev);
                self.relay.dirty_sync_fps.remove(&fp_lower);
            }
            connected_info.insert(
                fp_lower,
                (
                    peer.device.id.clone(),
                    peer.generation,
                    self.is_connected_peer_wan(peer),
                ),
            );
        }

        // Advance pending activation leases, promote active/upgraded sessions, and collect
        // quiescent confirmed metadata-sync sessions ready to auto-sleep.
        let mut to_promote: Vec<String> = Vec::new();
        let mut to_drop_stale: Vec<String> = Vec::new();
        let mut to_sleep: Vec<(String, DeviceId, u64)> = Vec::new();
        let on_demand = self.config.relay.on_demand_only;
        let lease_keys: Vec<String> = self.relay.metadata_sync_sessions.keys().cloned().collect();
        for fp in lease_keys {
            let Some(lease) = self.relay.metadata_sync_sessions.get(&fp).copied() else {
                continue;
            };
            match lease {
                MetadataSyncLease::PendingActivation { created_at } => {
                    if let Some((peer_id, generation, is_wan)) = connected_info.get(&fp) {
                        if !on_demand
                            || !*is_wan
                            || self.is_fp_user_busy(&fp, Some(peer_id.as_str()))
                        {
                            to_promote.push(fp);
                        } else {
                            self.relay.metadata_sync_sessions.insert(
                                fp,
                                MetadataSyncLease::Active {
                                    generation: *generation,
                                    settled_at: now,
                                    settled_rev: current_rev,
                                },
                            );
                        }
                    } else if now.saturating_duration_since(created_at)
                        >= METADATA_SYNC_PENDING_TIMEOUT
                    {
                        to_drop_stale.push(fp);
                    }
                }
                MetadataSyncLease::Active {
                    generation,
                    settled_at,
                    settled_rev,
                } => {
                    let Some((peer_id, cur_gen, is_wan)) = connected_info.get(&fp) else {
                        to_drop_stale.push(fp);
                        continue;
                    };
                    if *cur_gen != generation
                        || !on_demand
                        || !*is_wan
                        || self.is_fp_user_busy(&fp, Some(peer_id.as_str()))
                    {
                        to_promote.push(fp);
                        continue;
                    }
                    let published_confirmed =
                        self.personal.peer_published_revision(&fp) == Some(current_rev);
                    if !published_confirmed || settled_rev != current_rev {
                        self.relay.metadata_sync_sessions.insert(
                            fp,
                            MetadataSyncLease::Active {
                                generation,
                                settled_at: now,
                                settled_rev: current_rev,
                            },
                        );
                    } else if now.saturating_duration_since(settled_at)
                        >= METADATA_SYNC_IDLE_SLEEP_OUTBOUND
                    {
                        to_sleep.push((fp, peer_id.clone(), generation));
                    }
                }
            }
        }
        for fp in to_promote {
            self.promote_metadata_sync_session(&fp);
        }
        for fp in to_drop_stale {
            self.relay.metadata_sync_sessions.remove(&fp);
            self.relay.deferred_tea_sessions.remove(&fp);
            if self.relay.synced_workspace_rev.get(&fp) != Some(&current_rev) {
                self.relay.dirty_sync_fps.insert(fp.clone());
                self.record_metadata_sync_retry_backoff(&fp);
            }
        }
        let busy_inbound: Vec<String> = self
            .relay
            .inbound_on_demand_fps
            .iter()
            .filter(|fp| {
                connected_info.get(*fp).is_some_and(|(pid, _, is_wan)| {
                    !self.config.relay.on_demand_only
                        || !*is_wan
                        || self.is_fp_user_busy(fp, Some(pid.as_str()))
                })
            })
            .cloned()
            .collect();
        for fp in busy_inbound {
            self.promote_metadata_sync_session(&fp);
        }

        // When bandwidth-saving `on_demand_only` is enabled, transition any connected WAN session
        // that remains continuously idle after interactive use back into the auto-sleep lifecycle
        // so it stops renewing and cleanly releases its relay circuit.
        if on_demand {
            let mut active_wan_fps: HashSet<String> = HashSet::new();
            let mut idle_to_sleep_lease: Vec<(String, u64)> = Vec::new();
            for (fp, (peer_id, generation, is_wan)) in &connected_info {
                if !*is_wan {
                    continue;
                }
                active_wan_fps.insert(fp.clone());
                if self.is_fp_user_busy(fp, Some(peer_id.as_str()))
                    || self.relay.metadata_sync_sessions.contains_key(fp)
                {
                    self.relay.on_demand_idle_since.remove(fp);
                } else {
                    let idle_since = *self
                        .relay
                        .on_demand_idle_since
                        .entry(fp.clone())
                        .or_insert(now);
                    if now.saturating_duration_since(idle_since) >= ON_DEMAND_INTERACTIVE_IDLE_SLEEP
                    {
                        idle_to_sleep_lease.push((fp.clone(), *generation));
                    }
                }
            }
            self.relay
                .on_demand_idle_since
                .retain(|fp, _| active_wan_fps.contains(fp));
            for (fp, generation) in idle_to_sleep_lease {
                self.relay.on_demand_idle_since.remove(&fp);
                self.relay.metadata_sync_sessions.insert(
                    fp,
                    MetadataSyncLease::Active {
                        generation,
                        settled_at: now,
                        settled_rev: current_rev,
                    },
                );
            }
        } else {
            self.relay.on_demand_idle_since.clear();
        }

        // Auto-sleep quiescent outbound metadata-sync circuits pinned to their exact generation so
        // a concurrent LAN upgrade or replacement connection can never be closed.
        for (fp, device_id, generation) in to_sleep {
            self.relay.metadata_sync_sessions.remove(&fp);
            self.relay.deferred_tea_sessions.remove(&fp);
            self.relay
                .synced_workspace_rev
                .insert(fp.clone(), current_rev);
            self.relay.dirty_sync_fps.remove(&fp);
            self.relay
                .silent_disconnect_fps
                .insert(fp.clone(), generation);
            if let Some(ref hub) = self.hub_client {
                let _ = hub
                    .clone()
                    .for_connection(device_id.clone(), generation)
                    .send(HubCommand::RemovePeer {
                        device_id: device_id.clone(),
                    });
            }
            self.revoke_confirmed_relay_circuit_for_gen(&fp, Some(generation));
            self.push_diag_log(
                "info",
                "relay",
                &format!("工作空间同步已完成，跨网同步会话「{device_id}」已自动休眠"),
            );
        }

        // 1. Auto-connect reachable WAN personal members when on_demand_only is disabled,
        //    or perform lightweight Sync-on-Change metadata sync when on_demand_only is enabled.
        if self.effective_relay_enabled()
            && !self.config.relay.on_demand_only
            && self.build_relay_endpoint().is_some()
        {
            let local_fp = self.identity.fingerprint().full_hex().to_ascii_lowercase();
            let candidates: Vec<String> = self
                .personal
                .devices()
                .into_iter()
                .filter(|d| !d.paused)
                .map(|d| d.fingerprint.trim().to_ascii_lowercase())
                .filter(|fp| {
                    let stagger_ready = local_fp.as_str() < fp.as_str()
                        || self.relay.peer_ready_at.get(fp).is_some_and(|since| {
                            now.saturating_duration_since(*since)
                                >= RELAY_SECONDARY_AUTO_DIAL_STAGGER
                        });
                    !fp.is_empty()
                        && self.relay.online_fps.contains(fp)
                        && !self.is_peer_connected_by_fp(fp)
                        && !self.relay.in_flight_dials.contains_key(fp)
                        && !self.relay.pending_relay_circuits.contains_key(fp)
                        && !self.relay.metadata_sync_sessions.contains_key(fp)
                        && self.lan_addresses_for_fp(fp).is_none()
                        && stagger_ready
                        && self
                            .relay
                            .auto_dial_attempts
                            .get(fp)
                            .is_none_or(|r| r.next.is_some_and(|next| next <= now))
                })
                .collect();
            for fp in candidates {
                self.connect_peer_via_relay_inner(fp, None, false, false)
                    .await;
            }
        } else if self.effective_relay_enabled()
            && self.config.relay.on_demand_only
            && self.relay.presence_connected
            && self.build_relay_endpoint().is_some()
        {
            let local_fp = self.identity.fingerprint().full_hex().to_ascii_lowercase();
            let elapsed_since_change =
                now.saturating_duration_since(self.relay.workspace_rev_changed_at);
            let sync_candidates: Vec<String> = self
                .personal
                .devices()
                .into_iter()
                .filter(|d| !d.paused)
                .map(|d| d.fingerprint.trim().to_ascii_lowercase())
                .filter(|fp| {
                    !fp.is_empty()
                        && self.relay.online_fps.contains(fp)
                        && !self.is_peer_connected_by_fp(fp)
                        && !self.relay.in_flight_dials.contains_key(fp)
                        && !self.relay.pending_relay_circuits.contains_key(fp)
                        && !self.relay.metadata_sync_sessions.contains_key(fp)
                        && self.lan_addresses_for_fp(fp).is_none()
                        && self
                            .relay
                            .auto_dial_attempts
                            .get(fp)
                            .is_none_or(|r| r.next.is_some_and(|next| next <= now))
                        && should_trigger_metadata_sync(
                            &local_fp,
                            fp,
                            self.relay.synced_workspace_rev.get(fp).copied(),
                            current_rev,
                            self.relay.dirty_sync_fps.contains(fp),
                            elapsed_since_change,
                        )
                })
                .collect();
            for fp in sync_candidates {
                self.connect_peer_via_relay_inner(fp, None, false, true)
                    .await;
            }
        }

        // 2. Seamless WAN Relay -> P2P Direct (`DirectWan`) NAT hole-punching upgrade.
        // Expire any pending P2P offers whose peer never answered in time.
        let expired_offers: Vec<String> = self
            .relay
            .p2p_pending_offers
            .iter()
            .filter(|(_, o)| now.saturating_duration_since(o.created_at) > P2P_PENDING_OFFER_TTL)
            .map(|(fp, _)| fp.clone())
            .collect();
        for fp in expired_offers {
            if let Some(offer) = self.relay.p2p_pending_offers.remove(&fp)
                && let Some(ref hub) = self.hub_client
            {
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
                let _ = hub.record_p2p_attempt(rec);
            }
            self.relay.p2p_in_flight.remove(&fp);
            self.record_p2p_failure(&fp, now);
        }

        if self.effective_relay_enabled() && self.effective_relay_enable_p2p() {
            let local_fp = self.identity.fingerprint();
            let p2p_targets: Vec<(DeviceId, String, SocketAddr)> = self
                .connected_peers
                .iter()
                .filter_map(|peer| {
                    if !peer.connected {
                        return None;
                    }
                    let ConnectionPath::Relay { udp_addr, .. } = peer.connection_path else {
                        return None;
                    };
                    let fp_lower = peer.fingerprint.trim().to_ascii_lowercase();
                    if fp_lower.is_empty()
                        || !self.relay.p2p_capable_fps.contains_key(&fp_lower)
                        || self.relay.p2p_in_flight.contains(&fp_lower)
                        || self.relay.metadata_sync_sessions.contains_key(&fp_lower)
                        || self.relay.inbound_on_demand_fps.contains(&fp_lower)
                        || self.lan_addresses_for_fp(&fp_lower).is_some()
                    {
                        return None;
                    }
                    let remote_fp = PeerFingerprint::from_hex(&fp_lower)?;
                    // Deterministic initiator (`local_fp < remote_fp`) avoids simultaneous glare.
                    if local_fp.0 >= remote_fp.0 {
                        return None;
                    }
                    if !self.can_offer_p2p(&fp_lower, peer.device.id.as_str()) {
                        return None;
                    }
                    if let Some(retry) = self.relay.p2p_attempts.get(&fp_lower)
                        && retry.next.is_none_or(|next| next > now)
                    {
                        return None;
                    }
                    Some((peer.device.id.clone(), fp_lower, udp_addr))
                })
                .collect();
            for (peer_id, fp_lower, relay_udp_addr) in p2p_targets {
                self.start_p2p_upgrade_offer(peer_id, fp_lower, relay_udp_addr);
            }
        }

        // 3. Seamless LAN auto-upgrade for currently WAN-connected peers (Relay or P2P) that
        // reappear on LAN mDNS.
        if self.config.relay.auto_upgrade_lan {
            let upgrades: Vec<(String, String, Vec<String>)> = self
                .connected_peers
                .iter()
                .filter_map(|peer| {
                    if !peer.connected || !self.is_connected_peer_wan(peer) {
                        return None;
                    }
                    let peer_id = peer.device.id.as_str();
                    // Never disrupt an active input/control session.
                    if self.is_in_live_session(peer_id) {
                        return None;
                    }
                    let fp_lower = peer.fingerprint.trim().to_ascii_lowercase();
                    if self
                        .relay
                        .lan_upgrade_attempts
                        .get(&fp_lower)
                        .is_some_and(|r| r.next.is_none_or(|next| next > now))
                    {
                        return None;
                    }
                    let addrs = self.lan_addresses_for_fp(&fp_lower)?;
                    Some((peer_id.to_owned(), fp_lower, addrs))
                })
                .collect();
            for (peer_id, fp_lower, addrs) in upgrades {
                let entry = self
                    .relay
                    .lan_upgrade_attempts
                    .entry(fp_lower.clone())
                    .or_insert(RelayRetry {
                        next: None,
                        failures: 0,
                    });
                let cooldown = (10_u64 << entry.failures.min(2)).min(60);
                entry.failures = entry.failures.saturating_add(1);
                entry.next = Some(now + Duration::from_secs(cooldown));
                self.push_diag_log(
                    "info",
                    "relay",
                    &format!("检测到「{peer_id}」回到局域网，正在自动切回直连…"),
                );
                self.dial_personal(addrs, fp_lower, PersonalLink::Resume);
            }
        }

        // 4. In-place TTL renewal for long-lived relayed circuits (with idle rotation fallback on
        //    legacy relay servers that do not expose `/v1/renew`).
        self.drive_relay_circuit_renewals(now);
    }

    /// The peer is being viewed or controlled, in either direction.
    fn is_in_live_session(&self, peer_id: &str) -> bool {
        self.active_focus == peer_id
            || self.controlled_by.as_ref().is_some_and(|c| {
                (c.peer_id == peer_id && c.input_active)
                    || c.all_viewer_ids.iter().any(|viewer| viewer == peer_id)
            })
    }

    /// With a peer that agrees on the moment to switch, a direct path can be opened at any time.
    /// Otherwise the switch would cut into whatever is going on.
    fn can_offer_p2p(&self, fp_lower: &str, peer_id: &str) -> bool {
        self.relay.p2p_capable_fps.get(fp_lower) == Some(&true) || !self.is_in_live_session(peer_id)
    }

    fn allocate_relay_dial_id(&mut self) -> u64 {
        let id = self.relay.next_dial_id;
        self.relay.next_dial_id = self.relay.next_dial_id.wrapping_add(1).max(1);
        id
    }

    /// Promotes a staged pending relay lease once Hub confirms `connection_path` at `conn_gen`,
    /// and revokes any previously confirmed relay circuit that has been replaced (including P2P
    /// `DirectWan` or `DirectLan` takeovers).
    pub(super) fn confirm_hub_peer_path(
        &mut self,
        fp_lower: &str,
        conn_gen: u64,
        path: &ConnectionPath,
    ) {
        if fp_lower.is_empty() {
            return;
        }
        match *path {
            ConnectionPath::Relay { circuit_id, .. } => {
                self.relay.ever_relayed_fps.insert(fp_lower.to_owned());
                let promoted = self
                    .relay
                    .pending_relay_circuits
                    .get(fp_lower)
                    .is_some_and(|p| p.circuit_id == circuit_id)
                    .then(|| self.relay.pending_relay_circuits.remove(fp_lower))
                    .flatten();
                self.revoke_tracked_relay_circuit(fp_lower, Some(circuit_id));
                if let Some(mut lease) = promoted {
                    lease.confirmed_gen = Some(conn_gen);
                    self.relay
                        .active_relay_circuits
                        .insert(fp_lower.to_owned(), lease);
                } else if let Some(active) = self.relay.active_relay_circuits.get_mut(fp_lower)
                    && active.circuit_id == circuit_id
                {
                    active.confirmed_gen = Some(conn_gen);
                }
            }
            ConnectionPath::DirectLan | ConnectionPath::DirectWan => {
                self.revoke_tracked_relay_circuit(fp_lower, None);
            }
        }
    }

    pub(super) fn revoke_pending_relay_circuit_if_matches(&mut self, fp_lower: &str, cid: u64) {
        if self
            .relay
            .pending_relay_circuits
            .get(fp_lower)
            .is_some_and(|p| p.circuit_id == cid)
            && let Some(pending) = self.relay.pending_relay_circuits.remove(fp_lower)
        {
            spawn_revoke_relay_circuit(pending.endpoint, pending.circuit_id);
        }
    }

    pub(super) fn revoke_confirmed_relay_circuit_for_gen(
        &mut self,
        fp_lower: &str,
        disconnected_gen: Option<u64>,
    ) {
        let should_revoke = self
            .relay
            .active_relay_circuits
            .get(fp_lower)
            .is_some_and(|c| match (c.confirmed_gen, disconnected_gen) {
                (Some(active_gen), Some(disc_gen)) => active_gen == disc_gen,
                (None, _) => false,
                (Some(_), None) => !self.is_peer_connected_by_fp(fp_lower),
            });
        if !should_revoke {
            return;
        }
        if let Some(old) = self.relay.active_relay_circuits.remove(fp_lower) {
            spawn_revoke_relay_circuit(old.endpoint, old.circuit_id);
        }
    }

    pub(super) fn revoke_tracked_relay_circuit(
        &mut self,
        fp_lower: &str,
        keep_circuit_id: Option<u64>,
    ) {
        let should_revoke = self
            .relay
            .active_relay_circuits
            .get(fp_lower)
            .is_some_and(|c| Some(c.circuit_id) != keep_circuit_id);
        if !should_revoke {
            return;
        }
        let Some(old) = self.relay.active_relay_circuits.remove(fp_lower) else {
            return;
        };
        spawn_revoke_relay_circuit(old.endpoint, old.circuit_id);
    }

    pub(super) fn handle_relay_circuit_renewed(
        &mut self,
        session_gen: u64,
        fp_lower: &str,
        circuit_id: u64,
        result: Result<Option<u32>, String>,
    ) {
        if session_gen != self.session_gen {
            return;
        }
        let Some(lease) = self.relay.active_relay_circuits.get_mut(fp_lower) else {
            return;
        };
        if lease.circuit_id != circuit_id {
            return;
        }
        lease.renew_in_flight = false;
        match result {
            Ok(Some(new_ttl)) => {
                lease.ttl_secs = new_ttl;
                lease.expires_at = time::Instant::now() + Duration::from_secs(u64::from(new_ttl));
                self.push_diag_log(
                    "info",
                    "relay",
                    &format!("中继电路 #{circuit_id} 已原地无感续租（新 TTL {new_ttl}s）"),
                );
            }
            Ok(None) => {
                lease.server_lacks_renew = true;
            }
            Err(err) => {
                self.push_diag_log(
                    "info",
                    "relay",
                    &format!("中继电路 #{circuit_id} 续租暂未成功（将在稍后重试）：{err}"),
                );
            }
        }
    }

    fn expire_stale_pending_relay_circuits(&mut self, now: time::Instant) {
        let expired_pending: Vec<String> = self
            .relay
            .pending_relay_circuits
            .iter()
            .filter(|(_, lease)| {
                now.saturating_duration_since(lease.installed_at) >= PENDING_RELAY_CIRCUIT_TTL
            })
            .map(|(fp, _)| fp.clone())
            .collect();
        for fp in expired_pending {
            if let Some(stale) = self.relay.pending_relay_circuits.remove(&fp) {
                spawn_revoke_relay_circuit(stale.endpoint, stale.circuit_id);
            }
        }
    }

    fn drive_relay_circuit_renewals(&mut self, now: time::Instant) {
        self.expire_stale_pending_relay_circuits(now);

        let Some(active_endpoint) = self.build_relay_endpoint() else {
            return;
        };
        let local_fp = self.identity.fingerprint();
        let mut to_renew: Vec<(String, u64, RelayControlEndpoint)> = Vec::new();
        let mut to_rotate: Vec<String> = Vec::new();

        let keys: Vec<String> = self.relay.active_relay_circuits.keys().cloned().collect();
        for fp in keys {
            let connected_peer = self
                .connected_peers
                .iter()
                .find(|p| p.connected && p.fingerprint.eq_ignore_ascii_case(&fp));
            let Some((peer_id, live_circuit_id)) =
                connected_peer.and_then(|p| match p.connection_path {
                    ConnectionPath::Relay { circuit_id, .. } => {
                        Some((p.device.id.as_str().to_owned(), circuit_id))
                    }
                    _ => None,
                })
            else {
                continue;
            };
            // Sleeping or dormant-sync circuits should wind down instead of renewing indefinitely.
            if self.relay.metadata_sync_sessions.contains_key(&fp)
                || self.relay.inbound_on_demand_fps.contains(&fp)
            {
                continue;
            }
            let is_busy = self.is_fp_user_busy(&fp, Some(&peer_id));
            // In bandwidth-saving on-demand mode, only renew circuits while actively in use.
            if self.config.relay.on_demand_only && !is_busy {
                continue;
            }
            let in_flight = self.relay.in_flight_dials.contains_key(&fp);
            let Some(lease) = self.relay.active_relay_circuits.get_mut(&fp) else {
                continue;
            };
            if lease.circuit_id != live_circuit_id
                || lease.renew_in_flight
                || lease.endpoint != active_endpoint
            {
                continue;
            }
            let remaining = lease.expires_at.saturating_duration_since(now);
            let is_primary = PeerFingerprint::from_hex(&fp).is_some_and(|r| local_fp.0 < r.0);
            let cooled_down = lease.last_renew_attempt.is_none_or(|prev| {
                now.saturating_duration_since(prev) >= RELAY_RENEW_RETRY_INTERVAL
            });
            if lease.server_lacks_renew {
                let rotate_lead = if is_primary {
                    RELAY_FALLBACK_ROTATE_LEAD
                } else {
                    RELAY_FALLBACK_ROTATE_LEAD / 2
                };
                if remaining <= rotate_lead && cooled_down && !is_busy && !in_flight {
                    lease.last_renew_attempt = Some(now);
                    to_rotate.push(fp);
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
                to_renew.push((fp, lease.circuit_id, lease.endpoint.clone()));
            }
        }

        for (fp, circuit_id, ep) in to_renew {
            let tx = self.internal_tx.clone();
            let session_gen = self.session_gen;
            let secret_token = ep.bearer_token.clone();
            tokio::spawn(async move {
                let result = renew_relay_circuit(&ep, circuit_id, Some(RELAY_LEASE_TTL_SECS))
                    .await
                    .map_err(|e| redact_secret(&e.to_string(), &secret_token));
                let _ = tx.send(InternalEvent::RelayCircuitRenewed {
                    session_gen,
                    fp,
                    circuit_id,
                    result,
                });
            });
        }
        for fp in to_rotate {
            self.start_idle_relay_circuit_rotation(&fp, &active_endpoint);
        }
    }

    fn start_idle_relay_circuit_rotation(
        &mut self,
        fp_lower: &str,
        endpoint: &RelayControlEndpoint,
    ) {
        let Some(expected_fp) = PeerFingerprint::from_hex(fp_lower) else {
            return;
        };
        self.trust_store.sync_approved_codes(self.approved_codes());
        let Ok(node) = self.ensure_relay_node() else {
            return;
        };
        let dial_id = self.allocate_relay_dial_id();
        self.relay.silent_rotation_fps.insert(fp_lower.to_owned());
        self.push_diag_log(
            "info",
            "relay",
            "中继节点暂不支持原地续租，正在空闲窗口无感轮换新中继电路…",
        );

        let space = self.personal.clone();
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let session_gen = self.session_gen;
        let secret_token = endpoint.bearer_token.clone();
        let local_fp = self.identity.fingerprint();
        let ep = endpoint.clone();
        let ep_for_meta = endpoint.clone();
        let ep_for_dial = endpoint.clone();
        let fp_owned = fp_lower.to_owned();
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
                .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
                let allocated_cid = lease.circuit.id;
                let _ = tx.send(InternalEvent::RelayDialLeaseAllocated {
                    session_gen,
                    dial_id,
                    fp: fp_owned.clone(),
                    circuit_id: allocated_cid,
                    generation: lease.circuit.generation,
                });
                let res = async {
                    let (session, info) = node
                        .resume_via_relay_lease(&lease, expected_fp, RELAY_DIAL_TIMEOUT)
                        .await
                        .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
                    if session.remote_device().id == device.id {
                        session.close("duplicate device name");
                        return Err("两台设备同名，请先修改其中一台的设备名".into());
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
            let _ = tx.send(InternalEvent::RelayDialFinished {
                session_gen,
                dial_id,
                fp: fp_owned,
                manual: false,
                lease_meta,
                result,
            });
        });
        if let Some(prev) = self.relay.in_flight_dials.insert(
            fp_lower.to_owned(),
            InFlightDial {
                dial_id,
                started_at: time::Instant::now(),
                manual: false,
                silent_metadata_sync: false,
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

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(super) fn handle_save_relay_config(
        &mut self,
        enabled: Option<bool>,
        mode: Option<String>,
        control_addr: Option<String>,
        tls_sha256_pin: Option<String>,
        node_name: Option<String>,
        bearer_token: Option<SecretRelayToken>,
        on_demand_only: Option<bool>,
        sync_clipboard_over_wan: Option<bool>,
        auto_upgrade_lan: Option<bool>,
        enable_p2p: Option<bool>,
    ) {
        let saved_node_fields = control_addr.is_some()
            || tls_sha256_pin.is_some()
            || node_name.is_some()
            || bearer_token.is_some();
        let prev_eff_enabled = self.effective_relay_enabled();
        let prev_eff_mode = self.effective_relay_mode();
        let prev_eff_addr = self.effective_relay_control_addr();
        let prev_eff_pin = self.effective_relay_tls_pin();
        let prev_eff_name = self.effective_relay_node_name();
        let prev_eff_p2p = self.effective_relay_enable_p2p();

        let is_joined = self.personal.joined() && !self.personal.is_blocked();
        let mut presence_dirty = false;
        let mut policy_dirty = false;

        let mut enabled_on_demand = false;
        if let Some(v) = on_demand_only {
            enabled_on_demand = v && !self.config.relay.on_demand_only;
            self.config.relay.on_demand_only = v;
        }
        if let Some(v) = sync_clipboard_over_wan
            && self.config.relay.sync_clipboard_over_wan != v
        {
            self.config.relay.sync_clipboard_over_wan = v;
            policy_dirty = true;
        }
        if let Some(v) = auto_upgrade_lan {
            self.config.relay.auto_upgrade_lan = v;
        }
        if let Some(v) = enable_p2p {
            let reenabled = v && (!self.config.relay.enable_p2p || !prev_eff_p2p);
            self.config.relay.enable_p2p = v;
            if reenabled {
                self.relay.p2p_attempts.clear();
            }
        }

        let mut validated_token_update: Option<String> = None;
        let mut token_invalid = false;
        if let Some(SecretRelayToken(raw_token)) = bearer_token {
            let trimmed = raw_token.trim().to_owned();
            if !trimmed.is_empty() && trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
                token_invalid = true;
                self.push_toast(
                    "error",
                    "访问凭据格式无效",
                    "账号访问凭据不能包含空白或控制字符，未保存该凭据。",
                    None,
                );
            } else {
                validated_token_update = Some(trimmed);
            }
        }

        let mut workspace_save_failed = false;
        if is_joined {
            // Joined mode: store workspace relay config & secret EXCLUSIVELY in `PersonalSpace`
            // and ensure no stale local bootstrap fields or `relay-secret.json` remain on disk.
            if clear_local_bootstrap_relay_fields(&mut self.config.relay, &mut self.relay.secret) {
                let _ = self.relay.secret.save();
            }
            if !token_invalid {
                let has_ws = self.personal.workspace_relay().is_some();
                let touches_ws = enabled.is_some()
                    || mode.is_some()
                    || control_addr.is_some()
                    || tls_sha256_pin.is_some()
                    || node_name.is_some()
                    || enable_p2p.is_some()
                    || validated_token_update.is_some();
                if touches_ws {
                    let next_enabled = enabled.unwrap_or(prev_eff_enabled);
                    let next_mode = mode.map_or(prev_eff_mode, |m| {
                        if m.trim().eq_ignore_ascii_case("official") {
                            "official".to_owned()
                        } else {
                            "custom".to_owned()
                        }
                    });
                    let next_addr = control_addr.map_or(prev_eff_addr, |v| v.trim().to_owned());
                    let next_pin =
                        tls_sha256_pin.map_or(prev_eff_pin, |v| v.trim().to_ascii_lowercase());
                    let next_name = node_name.map_or(prev_eff_name, |v| v.trim().to_owned());
                    let next_p2p = enable_p2p.unwrap_or(prev_eff_p2p);

                    let incomplete_initial_toggle = !has_ws
                        && !saved_node_fields
                        && next_enabled
                        && next_mode == "custom"
                        && (next_addr.is_empty() || next_pin.len() != 64);

                    if incomplete_initial_toggle {
                        self.relay.pending_ui_enable_draft = next_enabled;
                        self.relay.pending_ui_mode_draft = Some(next_mode);
                        presence_dirty = true;
                    } else {
                        let (supplied_token, clear_token) = match validated_token_update {
                            Some(ref tok) if tok.is_empty() => (None, true),
                            Some(tok) => (Some(tok), false),
                            None => (None, false),
                        };
                        let input = WorkspaceRelayInput {
                            enabled: next_enabled,
                            mode: next_mode,
                            control_addr: next_addr,
                            tls_sha256_pin: next_pin,
                            node_name: next_name,
                            enable_p2p: next_p2p,
                            bearer_token: supplied_token,
                            clear_token,
                        };
                        match self.personal.set_workspace_relay(input) {
                            Ok(()) => {
                                self.relay.pending_ui_enable_draft = false;
                                self.relay.pending_ui_mode_draft = None;
                                self.personal_revision =
                                    (self.personal.revision(), self.personal.relay_revision());
                                presence_dirty = true;
                            }
                            Err(err) => {
                                workspace_save_failed = true;
                                if saved_node_fields {
                                    self.push_toast("warn", "节点参数尚未完整", &err, None);
                                }
                            }
                        }
                    }
                }
            }
        } else {
            // Unjoined pre-pair bootstrap mode: persist locally for same-relay discovery &
            // post-`admit()` promotion.
            if let Some(v) = enabled {
                if self.config.relay.enabled != v {
                    presence_dirty = true;
                }
                self.config.relay.enabled = v;
            }
            if let Some(v) = mode {
                let norm = if v.trim().eq_ignore_ascii_case("official") {
                    "official".to_owned()
                } else {
                    "custom".to_owned()
                };
                if self.config.relay.mode != norm {
                    self.config.relay.mode = norm;
                    presence_dirty = true;
                }
            }
            if let Some(v) = control_addr {
                let trimmed = v.trim().to_owned();
                if self.config.relay.control_addr != trimmed {
                    self.config.relay.control_addr = trimmed;
                    presence_dirty = true;
                }
            }
            if let Some(v) = tls_sha256_pin {
                let norm = v.trim().to_ascii_lowercase();
                if self.config.relay.tls_sha256_pin != norm {
                    self.config.relay.tls_sha256_pin = norm;
                    presence_dirty = true;
                }
            }
            if let Some(v) = node_name {
                v.trim().clone_into(&mut self.config.relay.node_name);
            }
            self.config.relay.normalize();
            if let Some(trimmed) = validated_token_update {
                if self.relay.secret.bearer_token != trimmed {
                    self.relay.secret.bearer_token = trimmed;
                    presence_dirty = true;
                }
                if let Err(err) = self.relay.secret.save() {
                    self.push_toast("error", "保存中继凭据失败", &err, None);
                }
            }
        }

        let persisted = self.persist_config();

        if presence_dirty {
            self.reconcile_relay_client();
        } else if policy_dirty {
            self.sync_all_peer_policies();
        }
        if enabled_on_demand {
            // Transition existing idle persistent WAN connections into the auto-sleep lifecycle
            // after any presence reconciliation so enabling bandwidth-saving on-demand mode stops
            // renewing them and releases idle links after quiescence.
            let now = time::Instant::now();
            let cur_rev = self.personal.workspace_revision();
            let idle_wan_peers: Vec<(String, u64)> = self
                .connected_peers
                .iter()
                .filter_map(|p| {
                    if !p.connected || !self.is_connected_peer_wan(p) {
                        return None;
                    }
                    let fp = p.fingerprint.trim().to_ascii_lowercase();
                    if fp.is_empty()
                        || self.is_fp_user_busy(&fp, Some(p.device.id.as_str()))
                        || self.relay.metadata_sync_sessions.contains_key(&fp)
                    {
                        return None;
                    }
                    Some((fp, p.generation))
                })
                .collect();
            for (fp, generation) in idle_wan_peers {
                self.relay.metadata_sync_sessions.insert(
                    fp,
                    MetadataSyncLease::Active {
                        generation,
                        settled_at: now,
                        settled_rev: cur_rev,
                    },
                );
            }
        }

        if saved_node_fields && persisted && !workspace_save_failed && !token_invalid {
            let msg = if self.effective_relay_enabled() {
                if self.personal.joined() {
                    "中继节点参数已保存并加密同步至工作空间所有设备。"
                } else {
                    "中继节点参数已保存并生效，首次配对后将自动同步至工作空间。"
                }
            } else {
                "中继节点参数已保存；开启「启用跨网连接」后立即生效。"
            };
            self.push_toast("ok", "已保存跨网节点配置", msg, None);
        }

        self.push_diag_log(
            "info",
            "relay",
            &format!(
                "已更新跨网连接配置（enabled={}, mode={}, on_demand_only={}, auto_upgrade_lan={}, enable_p2p={}, workspace_synced={}）",
                self.effective_relay_enabled(),
                self.effective_relay_mode(),
                self.config.relay.on_demand_only,
                self.config.relay.auto_upgrade_lan,
                self.effective_relay_enable_p2p(),
                self.effective_workspace_relay().is_some(),
            ),
        );
        self.push_state();
    }

    pub(super) fn handle_import_relay_uri(&mut self, uri: &SecretRelayUri) {
        let parsed = match RelayProfileUri::parse(&uri.0) {
            Ok(p) => p,
            Err(err) => {
                self.push_toast("error", "配置链接无效", &err, None);
                return;
            }
        };
        if self.personal.joined() && !self.personal.is_blocked() {
            let input = WorkspaceRelayInput {
                enabled: self.effective_relay_enabled(),
                mode: "custom".to_owned(),
                control_addr: parsed.control_addr.trim().to_owned(),
                tls_sha256_pin: parsed.tls_sha256_pin.trim().to_ascii_lowercase(),
                node_name: parsed.name.unwrap_or_default().trim().to_owned(),
                enable_p2p: self.effective_relay_enable_p2p(),
                bearer_token: Some(parsed.bearer_token),
                clear_token: false,
            };
            if let Err(err) = self.personal.set_workspace_relay(input) {
                self.push_toast("error", "同步工作空间中继配置失败", &err, None);
                return;
            }
            self.purge_local_bootstrap_relay();
            self.personal_revision = (self.personal.revision(), self.personal.relay_revision());
        } else {
            "custom".clone_into(&mut self.config.relay.mode);
            self.config.relay.control_addr = parsed.control_addr;
            self.config.relay.tls_sha256_pin = parsed.tls_sha256_pin;
            self.config.relay.node_name = parsed.name.unwrap_or_default();
            self.config.relay.normalize();

            self.relay.secret.bearer_token = parsed.bearer_token;
            if let Err(err) = self.relay.secret.save() {
                self.push_toast("error", "保存中继凭据失败", &err, None);
                return;
            }
            let _ = self.persist_config();
        }
        self.reconcile_relay_client();
        self.push_diag_log("ok", "relay", "已通过配置链接导入自建中继节点参数");
        self.push_event("relay_uri_imported", &json!({ "ok": true }));
        let msg = if self.effective_relay_enabled() {
            if self.personal.joined() {
                "节点参数与访问凭据已同步至工作空间，正在连接中继节点。"
            } else {
                "节点参数与访问凭据已保存，正在连接中继节点。"
            }
        } else {
            "节点参数与访问凭据已保存；开启上方「启用跨网连接」后立即生效。"
        };
        self.push_toast("ok", "已导入中继节点配置", msg, None);
        self.push_state();
    }

    pub(super) fn handle_copy_relay_uri(&self) {
        let eff_addr = self.effective_relay_control_addr();
        let eff_pin = self.effective_relay_tls_pin();
        let eff_token = self.effective_relay_bearer_token();
        let addr = eff_addr.trim();
        let pin = eff_pin.trim();
        let token = eff_token.trim();
        let pin_ok = pin.len() == 64 && pin.bytes().all(|b| b.is_ascii_hexdigit());
        if addr.is_empty() || !pin_ok || token.is_empty() {
            self.push_toast(
                "warn",
                "配置不完整",
                "请先保存有效的控制地址、64 位证书指纹和访问凭据后再复制链接。",
                None,
            );
            return;
        }
        let eff_name = self.effective_relay_node_name();
        let name = eff_name.trim();
        let profile = RelayProfileUri {
            control_addr: addr.to_owned(),
            tls_sha256_pin: pin.to_ascii_lowercase(),
            bearer_token: token.to_owned(),
            name: (!name.is_empty()).then(|| name.to_owned()),
        };
        let uri = profile.to_uri();
        let _ = self
            .proxy
            .send_event(UiPushEvent::CopyRelayUri(SecretRelayUri(uri)));
    }

    pub(super) fn handle_test_relay_connection(
        &mut self,
        control_addr: Option<&str>,
        tls_sha256_pin: Option<&str>,
        bearer_token: Option<&SecretRelayToken>,
    ) {
        let endpoint = match self.build_relay_endpoint_for_probe(
            control_addr,
            tls_sha256_pin,
            bearer_token.map(|t| t.0.as_str()),
        ) {
            Ok(ep) => ep,
            Err(err) => {
                let rep = RelayProbeReport {
                    error: Some(err.clone()),
                    ..RelayProbeReport::default()
                };
                self.push_event(
                    "relay_probe",
                    &serde_json::to_value(&rep).unwrap_or_else(|_| json!({})),
                );
                self.push_toast("warn", "无法测试连通性", &err, None);
                return;
            }
        };
        let matches_active = self.build_relay_endpoint().as_ref() == Some(&endpoint);
        let probe_presence_gen = self.relay.presence_gen;
        let tx = self.internal_tx.clone();
        let secret_token = endpoint.bearer_token.clone();
        tokio::spawn(async move {
            let mut report = probe_relay_endpoint(&endpoint, RELAY_PROBE_TIMEOUT).await;
            if let Some(ref mut err) = report.error {
                *err = redact_secret(err, &secret_token);
            }
            let _ = tx.send(InternalEvent::RelayProbeFinished {
                probe_presence_gen,
                matches_active,
                report,
            });
        });
    }

    pub(super) fn handle_relay_probe_finished(
        &mut self,
        probe_presence_gen: u64,
        matches_active: bool,
        report: &RelayProbeReport,
    ) {
        self.relay.last_probe = Some(report.clone());
        let affects_live = self.effective_relay_enabled()
            && matches_active
            && probe_presence_gen == self.relay.presence_gen;
        apply_probe_to_relay_status(
            &mut self.relay.status,
            self.relay.presence_connected,
            affects_live,
            report,
        );
        self.push_event(
            "relay_probe",
            &serde_json::to_value(report).unwrap_or_else(|_| json!({})),
        );
        if report.tls_ok && report.auth_ok && report.udp_ok {
            let udp = report
                .udp_rtt_ms
                .map_or_else(|| "正常".to_owned(), |ms| format!("{ms:.1} ms"));
            self.push_diag_log(
                "ok",
                "relay",
                &format!("中继节点连通性探测通过（UDP {udp}）"),
            );
            self.push_toast(
                "ok",
                "中继节点连通正常",
                &format!("TLS、鉴权与 UDP 转发均通过（UDP 延迟 {udp}）。"),
                None,
            );
        } else {
            let reason = report
                .error
                .as_deref()
                .map_or_else(|| "探测未通过".to_owned(), format_relay_error);
            self.push_diag_log(
                "warn",
                "relay",
                &format!("中继节点连通性探测未通过：{reason}"),
            );
            self.push_toast("warn", "中继节点探测未通过", &reason, None);
        }
        self.push_state();
    }

    pub(super) fn on_peer_wan_p2p_ready(
        &mut self,
        full_fingerprint_hex: &str,
        supports_handoff: bool,
    ) {
        let fp_lower = full_fingerprint_hex.trim().to_ascii_lowercase();
        if fp_lower.len() == 64 {
            self.relay
                .p2p_capable_fps
                .insert(fp_lower.clone(), supports_handoff);
            // Allow immediate first P2P attempt after a fresh Relay connection completes.
            self.relay.p2p_attempts.remove(&fp_lower);
        }
    }

    fn record_p2p_failure(&mut self, fp_lower: &str, now: time::Instant) {
        let entry = self
            .relay
            .p2p_attempts
            .entry(fp_lower.to_owned())
            .or_insert(RelayRetry {
                next: None,
                failures: 0,
            });
        let delay = next_p2p_retry_delay_secs(entry.failures);
        entry.failures = entry.failures.saturating_add(1);
        entry.next = Some(now + Duration::from_secs(delay));
    }

    /// Tries again soon without counting a failure: the path itself was not the problem.
    fn defer_p2p_attempt(&mut self, fp_lower: &str) {
        self.relay
            .p2p_attempts
            .entry(fp_lower.to_owned())
            .or_insert(RelayRetry {
                next: None,
                failures: 0,
            })
            .next = Some(time::Instant::now() + P2P_BUSY_RETRY);
    }

    fn start_p2p_upgrade_offer(
        &mut self,
        peer_id: DeviceId,
        fp_lower: String,
        relay_udp_addr: SocketAddr,
    ) {
        let attempt_id = self.relay.next_p2p_attempt_id;
        self.relay.next_p2p_attempt_id = self.relay.next_p2p_attempt_id.wrapping_add(1).max(1);
        self.relay.p2p_in_flight.insert(fp_lower.clone());
        let tx = self.internal_tx.clone();
        let session_gen = self.session_gen;
        let secret_token = self.effective_relay_bearer_token();

        tokio::spawn(async move {
            let started = time::Instant::now();
            let result = async {
                let punch_token = generate_p2p_punch_token().map_err(|e| e.to_string())?;
                let opts = P2pDiscoveryOptions {
                    stun_timeout: P2P_STUN_TIMEOUT,
                    ..P2pDiscoveryOptions::default()
                };
                let bundle = P2pPathBundle::prepare(relay_udp_addr, punch_token, &opts)
                    .await
                    .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
                Ok::<_, String>(Box::new(bundle))
            }
            .await;

            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let _ = tx.send(InternalEvent::P2pOfferReady {
                session_gen,
                fp: fp_lower,
                peer_id,
                attempt_id,
                stun_addr: relay_udp_addr,
                duration_ms,
                result,
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_p2p_offer_ready(
        &mut self,
        session_gen: u64,
        fp_lower: &str,
        peer_id: DeviceId,
        attempt_id: u64,
        stun_addr: SocketAddr,
        duration_ms: u64,
        result: Result<Box<P2pPathBundle>, String>,
    ) {
        if session_gen != self.session_gen {
            return;
        }
        let bundle = match result {
            Ok(bundle) => *bundle,
            Err(err) => {
                self.relay.p2p_in_flight.remove(fp_lower);
                self.record_p2p_failure(fp_lower, time::Instant::now());
                if let Some(ref hub) = self.hub_client {
                    let _ = hub.record_p2p_attempt(P2pAttemptRecord {
                        peer_id: peer_id.as_str().to_owned(),
                        role: "initiator".to_owned(),
                        attempt_id,
                        outcome: P2pAttemptOutcome::Failed,
                        duration_ms,
                        detail: Some(err.clone()),
                        ..P2pAttemptRecord::default()
                    });
                }
                self.push_diag_log(
                    "info",
                    "p2p",
                    &format!("「{peer_id}」P2P 候选探测未就绪（{err}），继续保持中继转发"),
                );
                return;
            }
        };
        let still_relayed = self.connected_peers.iter().any(|p| {
            p.connected
                && p.device.id == peer_id
                && p.connection_path.is_relay()
                && p.fingerprint.eq_ignore_ascii_case(fp_lower)
        });
        let Some(hub) = self.hub_client.clone() else {
            self.relay.p2p_in_flight.remove(fp_lower);
            return;
        };
        if !still_relayed || !self.effective_relay_enabled() || !self.effective_relay_enable_p2p() {
            self.relay.p2p_in_flight.remove(fp_lower);
            return;
        }

        let ports = bundle.local_ports_summary();
        let nat_desc = bundle.nat_profile.summary_zh();
        let candidates = bundle.wire_candidates();
        let punch_token = bundle.punch_token;
        let cand_count = candidates.len();
        self.push_diag_log(
            "info",
            "p2p",
            &format!(
                "正在向「{peer_id}」发起 P2P 双栈打洞（本地 UDP {ports}，候选 {cand_count} 个，{nat_desc}）…"
            ),
        );
        self.relay.p2p_pending_offers.insert(
            fp_lower.to_owned(),
            PendingP2pOffer {
                attempt_id,
                peer_id: peer_id.clone(),
                bundle,
                created_at: time::Instant::now(),
            },
        );
        let _ = hub.send_wan_p2p_signal(
            peer_id,
            WanP2pSignal::Offer {
                attempt_id,
                stun_addr,
                candidates,
                punch_token,
            },
        );
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    pub(super) fn handle_wan_p2p_signal(
        &mut self,
        from: DeviceId,
        full_fingerprint_hex: &str,
        relay_udp_addr: Option<SocketAddr>,
        supports_symmetric_v2: bool,
        peer_observed_ip: Option<IpAddr>,
        symmetric_v2_secret: Option<P2pV2Secret>,
        signal: WanP2pSignal,
    ) {
        let fp_lower = full_fingerprint_hex.trim().to_ascii_lowercase();
        if fp_lower.len() != 64
            || self.personal.is_blocked()
            || !self.personal.allows(&fp_lower)
            || !self.effective_relay_enabled()
            || !self.effective_relay_enable_p2p()
            || self.reconnect_paused
        {
            if let WanP2pSignal::Offer { attempt_id, .. } = signal
                && let Some(ref hub) = self.hub_client
            {
                let _ = hub.send_wan_p2p_signal(
                    from,
                    WanP2pSignal::Reject {
                        attempt_id,
                        reason: "P2P disabled or peer not permitted".to_owned(),
                    },
                );
            }
            return;
        }
        // Use ONLY the authoritative live signaling session's capability, relay-attested peer IP,
        // and TLS-1.3-exporter-derived Phase-2 secret — never backfill from cached readiness maps.
        let not_paused = self
            .personal
            .devices()
            .into_iter()
            .any(|d| !d.paused && d.fingerprint.eq_ignore_ascii_case(&fp_lower));
        let Some(expected_fp) = PeerFingerprint::from_hex(&fp_lower) else {
            return;
        };
        if !not_paused {
            return;
        }

        match signal {
            // Only sent on a connection that is about to take over, never on the current one.
            WanP2pSignal::Ready => {}
            WanP2pSignal::Offer {
                attempt_id,
                stun_addr,
                candidates,
                punch_token,
            } => {
                // Enforce deterministic Responder role (`peer_fp < local_fp`) and active Relay session.
                let Some(own_relay_udp) = relay_udp_addr else {
                    return;
                };
                if expected_fp.0 >= self.identity.fingerprint().0 {
                    return;
                }
                let busy = self.relay.p2p_in_flight.contains(&fp_lower)
                    || self.relay.metadata_sync_sessions.contains_key(&fp_lower)
                    || self.relay.inbound_on_demand_fps.contains(&fp_lower)
                    || !self.can_offer_p2p(&fp_lower, from.as_str());
                if busy {
                    if let Some(ref hub) = self.hub_client {
                        let _ = hub.send_wan_p2p_signal(
                            from,
                            WanP2pSignal::Reject {
                                attempt_id,
                                reason: "peer busy".to_owned(),
                            },
                        );
                    }
                    return;
                }
                // Never trust an arbitrary third-party STUN IP from a peer: pin strictly to our
                // active Relay UDP endpoint (or same IP if shard port matches).
                let effective_stun = if stun_addr.ip() == own_relay_udp.ip() {
                    stun_addr
                } else {
                    own_relay_udp
                };
                self.trust_store.sync_approved_codes(self.approved_codes());
                let node = match self.ensure_relay_node() {
                    Ok(n) => n,
                    Err(err) => {
                        self.push_diag_log("warn", "p2p", &format!("应答 P2P 打洞失败：{err}"));
                        return;
                    }
                };
                let Some(hub) = self.hub_client.clone() else {
                    return;
                };
                self.relay.p2p_in_flight.insert(fp_lower.clone());
                let space = self.personal.clone();
                let local_device = self.local_device.clone();
                let tx = self.internal_tx.clone();
                let session_gen = self.session_gen;
                let secret_token = self.effective_relay_bearer_token();

                let verified_peer_ipv4 = peer_observed_ip.and_then(|ip| match ip {
                    IpAddr::V4(v4) => Some(v4),
                    IpAddr::V6(_) => None,
                });

                tokio::spawn(async move {
                    let started = time::Instant::now();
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
                                .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
                        record.apply_bundle_telemetry(&bundle.telemetry_summary());
                        let local_candidates = bundle.wire_candidates();

                        let _ = hub.send_wan_p2p_signal(
                            from.clone(),
                            WanP2pSignal::Answer {
                                attempt_id,
                                candidates: local_candidates,
                            },
                        );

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
                            .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
                        if session.remote_device().id == local_device.id {
                            session.close("duplicate device name");
                            return Err("两台设备同名".to_owned());
                        }
                        space.admit(&session, &local_device).await?;
                        record.strategy = Some(strategy);
                        record.path_kind = Some(path_kind);
                        record.established_rtt_ms = Some(session.rtt().as_secs_f64() * 1000.0);
                        Ok((session, strategy))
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
                    let _ = tx.send(InternalEvent::P2pUpgradeFinished {
                        session_gen,
                        fp: fp_lower,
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
                let Some(offer) = self.relay.p2p_pending_offers.remove(&fp_lower) else {
                    return;
                };
                if offer.attempt_id != attempt_id || offer.peer_id != from {
                    self.relay.p2p_in_flight.remove(&fp_lower);
                    return;
                }
                self.trust_store.sync_approved_codes(self.approved_codes());
                let node = match self.ensure_relay_node() {
                    Ok(n) => n,
                    Err(err) => {
                        self.relay.p2p_in_flight.remove(&fp_lower);
                        self.push_diag_log("warn", "p2p", &format!("发起 P2P 打洞失败：{err}"));
                        return;
                    }
                };
                let space = self.personal.clone();
                let local_device = self.local_device.clone();
                let tx = self.internal_tx.clone();
                let session_gen = self.session_gen;
                let secret_token = self.effective_relay_bearer_token();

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
                            .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
                        if session.remote_device().id == local_device.id {
                            session.close("duplicate device name");
                            return Err("两台设备同名".to_owned());
                        }
                        space.admit(&session, &local_device).await?;
                        record.strategy = Some(strategy);
                        record.path_kind = Some(path_kind);
                        record.established_rtt_ms = Some(session.rtt().as_secs_f64() * 1000.0);
                        Ok((session, strategy))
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
                    let _ = tx.send(InternalEvent::P2pUpgradeFinished {
                        session_gen,
                        fp: fp_lower,
                        peer_id: from,
                        record: Box::new(record),
                        result,
                    });
                });
            }
            WanP2pSignal::Reject { attempt_id, reason } => {
                if self
                    .relay
                    .p2p_pending_offers
                    .get(&fp_lower)
                    .is_some_and(|o| o.attempt_id == attempt_id)
                {
                    let offer = self.relay.p2p_pending_offers.remove(&fp_lower);
                    self.relay.p2p_in_flight.remove(&fp_lower);
                    if let Some(ref hub) = self.hub_client {
                        let mut rec = P2pAttemptRecord {
                            peer_id: from.as_str().to_owned(),
                            role: "initiator".to_owned(),
                            attempt_id,
                            outcome: P2pAttemptOutcome::Rejected,
                            duration_ms: offer.as_ref().map_or(0, |o| {
                                u64::try_from(o.created_at.elapsed().as_millis())
                                    .unwrap_or(u64::MAX)
                            }),
                            detail: Some(reason.clone()),
                            ..P2pAttemptRecord::default()
                        };
                        if let Some(ref o) = offer {
                            rec.apply_bundle_telemetry(&o.bundle.telemetry_summary());
                        }
                        let _ = hub.record_p2p_attempt(rec);
                    }
                    if is_busy_reject(&reason) {
                        self.defer_p2p_attempt(&fp_lower);
                    } else {
                        self.record_p2p_failure(&fp_lower, time::Instant::now());
                    }
                    self.push_diag_log(
                        "info",
                        "p2p",
                        &format!("「{from}」暂未接受 P2P 升级（{reason}），继续保持中继转发"),
                    );
                }
            }
        }
    }

    /// Hands a finished direct connection to the hub, which switches to it once neither side is
    /// in the middle of something. The relay stays in use until then.
    pub(super) fn begin_p2p_handoff(
        &mut self,
        fp_lower: String,
        peer_id: &DeviceId,
        session: PeerSession,
        strategy: PunchStrategy,
    ) {
        let leader = self.identity.fingerprint().0 < session.remote_fingerprint().0;
        let accepted = self.admit_peer_session(&session)
            && self
                .hub_client
                .as_ref()
                .is_some_and(|hub| hub.upgrade_path(session.clone(), leader).is_ok());
        if !accepted {
            session.close("path upgrade refused");
            self.handle_p2p_upgrade_finished(
                &fp_lower,
                peer_id,
                false,
                None,
                None,
                Some("身份已变化"),
            );
            return;
        }
        self.push_diag_log(
            "info",
            "p2p",
            &format!("「{peer_id}」P2P 直连已打通，等待双方空闲的一刻切换"),
        );
        self.relay
            .p2p_handoffs
            .insert(fp_lower, PendingHandoff { session, strategy });
    }

    pub(super) fn handle_path_upgrade_finished(
        &mut self,
        peer_id: &DeviceId,
        result: Result<(), String>,
    ) {
        let Some(fp_lower) = self
            .relay
            .p2p_handoffs
            .iter()
            .find_map(|(fp, h)| (h.session.remote_device().id == *peer_id).then(|| fp.clone()))
        else {
            return;
        };
        let Some(PendingHandoff { session, strategy }) = self.relay.p2p_handoffs.remove(&fp_lower)
        else {
            return;
        };
        match result {
            Ok(()) => {
                self.register_peer_session(&session, None);
                let rtt_ms = session.rtt().as_secs_f64() * 1000.0;
                self.handle_p2p_upgrade_finished(
                    &fp_lower,
                    peer_id,
                    true,
                    Some(rtt_ms),
                    Some(strategy),
                    None,
                );
            }
            Err(reason) => {
                self.relay.p2p_in_flight.remove(&fp_lower);
                self.defer_p2p_attempt(&fp_lower);
                self.push_diag_log(
                    "info",
                    "p2p",
                    &format!("「{peer_id}」未切换到 P2P 直连（{reason}），继续保持中继转发"),
                );
            }
        }
    }

    pub(super) fn handle_p2p_upgrade_finished(
        &mut self,
        fp_lower: &str,
        peer_id: &DeviceId,
        ok: bool,
        rtt_ms: Option<f64>,
        strategy: Option<PunchStrategy>,
        err: Option<&str>,
    ) {
        self.relay.p2p_in_flight.remove(fp_lower);
        self.relay.p2p_pending_offers.remove(fp_lower);
        if ok {
            // Defer revoking the superseded relay circuit until Hub confirms the new `DirectWan`
            // session via `PeerConnected` / `LayoutChanged`.
            self.relay.p2p_attempts.remove(fp_lower);
            let rtt_str = rtt_ms.map_or_else(|| "-".to_owned(), |ms| format!("{ms:.1} ms"));
            let via = strategy.map_or("P2P 直连", PunchStrategy::label_zh);
            self.push_diag_log(
                "ok",
                "p2p",
                &format!("已将「{peer_id}」无感升级为跨网 P2P 直连（{via} · 延迟 {rtt_str}）"),
            );
        } else {
            self.record_p2p_failure(fp_lower, time::Instant::now());
            let reason = err.unwrap_or("打洞超时");
            self.push_diag_log(
                "info",
                "p2p",
                &format!("「{peer_id}」P2P 直连未打通（{reason}），继续保持中继转发"),
            );
        }
    }

    /// Initiates an outbound cross-relay initial pairing (`PersonalLink::Pair`) to an unjoined
    /// peer discovered on the same relay account, waiting for two-sided human pairing confirmation.
    #[allow(clippy::too_many_lines)]
    pub(super) async fn dial_personal_pair_via_relay(
        &mut self,
        code: &str,
        relay_fingerprint: Option<&str>,
    ) {
        if self.personal.is_blocked() {
            self.push_toast(
                "error",
                "无法加入我的设备",
                "当前个人空间名册处于阻塞状态，请先处理异常后再试。",
                None,
            );
            return;
        }
        let resolved_fp = relay_fingerprint
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 64)
            .or_else(|| {
                self.relay
                    .discovered_peers
                    .iter()
                    .find(|(_, card)| card.fingerprint.eq_ignore_ascii_case(code.trim()))
                    .map(|(fp, _)| fp.clone())
            });
        let Some(fp_lower) = resolved_fp else {
            self.push_toast(
                "warn",
                "设备已不在可发现列表",
                "请确认对方仍在线且开放配对发现后再试。",
                None,
            );
            return;
        };
        let Some(expected_fp) = PeerFingerprint::from_hex(&fp_lower) else {
            self.push_toast("error", "设备指纹无效", "无法识别目标设备指纹。", None);
            return;
        };
        if !expected_fp.short_code().eq_ignore_ascii_case(code.trim()) {
            self.push_toast(
                "error",
                "配对码校验不一致",
                "目标设备身份与所核对的配对码不一致，已中止配对。",
                None,
            );
            return;
        }
        if self.relay.in_flight_pair_handshakes.contains(&fp_lower) {
            self.push_toast(
                "info",
                "正在等待对方确认",
                "已向该设备发起跨网配对请求，请在对方设备上点击允许。",
                None,
            );
            return;
        }
        let Some(endpoint) = self.build_relay_endpoint() else {
            self.push_toast(
                "warn",
                "跨网连接未就绪",
                "请先在「设置 → 跨网连接」完成节点配置并开启服务。",
                Some("relay"),
            );
            return;
        };
        if !self.platform_ready {
            self.try_init_platform().await;
        }
        let node = match self.ensure_relay_node() {
            Ok(node) => node,
            Err(err) => {
                self.push_toast("error", "无法发起跨网配对", &err, None);
                return;
            }
        };

        self.relay
            .in_flight_pair_handshakes
            .insert(fp_lower.clone());
        self.in_flight_personal_admissions = self.in_flight_personal_admissions.saturating_add(1);
        let space = self.personal.clone();
        let device = self.local_device.clone();
        let tx = self.internal_tx.clone();
        let session_gen = self.session_gen;
        let secret_token = self.effective_relay_bearer_token();
        let local_fp = self.identity.fingerprint();
        let ep_for_meta = endpoint.clone();
        let fp_task = fp_lower;

        tokio::spawn(async move {
            let outcome = async {
                let lease = rendezvous_pair_via_relay(
                    &endpoint,
                    local_fp,
                    expected_fp,
                    Some(RELAY_LEASE_TTL_SECS),
                    true,
                )
                .await
                .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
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
                        .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
                    if session.remote_fingerprint() != expected_fp
                        || session.personal_link() != Some(PersonalLink::Pair)
                    {
                        session.close("relay pair identity mismatch");
                        return Err("对方身份已变化，请重新核对配对码".into());
                    }
                    if session.remote_device().id == device.id {
                        session.close("duplicate device name");
                        return Err("两台设备同名，请先修改其中一台的设备名".into());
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
            let _ = tx.send(InternalEvent::RelayPairOutboundFinished {
                session_gen,
                fp: fp_task,
                lease_meta,
                result,
            });
        });
    }

    /// Handles an incoming `purpose: "pair"` rendezvous over the same relay account.
    ///
    /// Strictly enforces local discoverability (`listening && !effective_require_trusted_pairing()`),
    /// completes ONLY the per-session pinned QUIC `PersonalLink::Pair` handshake (NEVER calling
    /// `space.admit` or adding to `DeskHubRuntime`), and routes the unapproved session into
    /// `pending_inbound` for explicit human pairing-code verification.
    #[allow(clippy::too_many_lines)]
    async fn handle_inbound_relay_pair_rendezvous(&mut self, peer_fp: String, lease: RelayLease) {
        let fp_lower = peer_fp.trim().to_ascii_lowercase();
        let Some(expected_fp) = PeerFingerprint::from_hex(&fp_lower) else {
            return;
        };
        if expected_fp == self.identity.fingerprint() {
            return;
        }
        let ep_opt = self.build_relay_endpoint();
        if !self.listening || self.effective_require_trusted_pairing() {
            if let Some(ep) = ep_opt {
                spawn_revoke_relay_circuit(ep, lease.circuit.id);
            }
            self.push_diag_log(
                "warn",
                "relay",
                "已拦截未配对设备的跨网配对请求（当前为仅允许已配对设备或暂不接收模式）",
            );
            return;
        }
        if self.personal.is_blocked()
            || self.personal.allows(&fp_lower)
            || self
                .personal
                .devices()
                .into_iter()
                .any(|d| d.fingerprint.eq_ignore_ascii_case(&fp_lower))
        {
            if let Some(ep) = ep_opt {
                spawn_revoke_relay_circuit(ep, lease.circuit.id);
            }
            return;
        }
        if self.relay.in_flight_pair_handshakes.contains(&fp_lower)
            || self.relay.in_flight_pair_handshakes.len() >= 4
        {
            if let Some(ep) = ep_opt {
                spawn_revoke_relay_circuit(ep, lease.circuit.id);
            }
            return;
        }
        if !self.platform_ready {
            self.try_init_platform().await;
        }
        let node = match self.ensure_relay_node() {
            Ok(node) => node,
            Err(err) => {
                if let Some(ep) = ep_opt {
                    spawn_revoke_relay_circuit(ep, lease.circuit.id);
                }
                self.push_diag_log("warn", "relay", &format!("应答跨网配对握手失败：{err}"));
                return;
            }
        };

        self.relay
            .in_flight_pair_handshakes
            .insert(fp_lower.clone());
        let local_id = self.local_device.id.clone();
        let tx = self.internal_tx.clone();
        let session_gen = self.session_gen;
        let secret_token = self.effective_relay_bearer_token();
        let lease_meta = ep_opt
            .clone()
            .map(|ep| (lease.circuit.id, lease.expires_in_secs, ep));
        let allocated_cid = lease.circuit.id;
        let fp_task = fp_lower;

        tokio::spawn(async move {
            let result = async {
                let (session, _info) = node
                    .connect_via_relay_lease(
                        &lease,
                        expected_fp,
                        PersonalLink::Pair,
                        RELAY_DIAL_TIMEOUT,
                    )
                    .await
                    .map_err(|e| redact_secret(&e.to_string(), &secret_token))?;
                if session.remote_fingerprint() != expected_fp
                    || session.personal_link() != Some(PersonalLink::Pair)
                {
                    session.close("relay pair identity mismatch");
                    return Err("跨网配对身份校验失败".into());
                }
                if session.remote_device().id == local_id {
                    session.close("duplicate device name");
                    return Err("两台设备同名，请先修改其中一台的设备名".into());
                }
                Ok(session)
            }
            .await;
            if result.is_err()
                && let Some(ep) = ep_opt
            {
                let _ = revoke_relay_circuit(&ep, allocated_cid).await;
            }
            let _ = tx.send(InternalEvent::RelayInboundPairReady {
                session_gen,
                fp: fp_task,
                lease_meta,
                result,
            });
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BootstrapRelayOutcome {
    pub(super) promoted: bool,
    pub(super) purged_local: bool,
    pub(super) error: Option<String>,
}

/// Clears local bootstrap relay endpoint fields and in-memory bearer token while preserving
/// machine-local preferences (`on_demand_only`, `auto_upgrade_lan`).
pub(super) fn clear_local_bootstrap_relay_fields(
    relay_cfg: &mut crate::config::RelayConfig,
    secret: &mut RelaySecretStore,
) -> bool {
    let had_fields = relay_cfg.enabled
        || relay_cfg.mode != "custom"
        || !relay_cfg.control_addr.is_empty()
        || !relay_cfg.tls_sha256_pin.is_empty()
        || !relay_cfg.node_name.is_empty()
        || !secret.bearer_token.is_empty();
    relay_cfg.enabled = false;
    "custom".clone_into(&mut relay_cfg.mode);
    relay_cfg.control_addr.clear();
    relay_cfg.tls_sha256_pin.clear();
    relay_cfg.node_name.clear();
    secret.bearer_token.clear();
    had_fields
}

/// Atomically promotes a valid local bootstrap relay profile into `personal` if and only if
/// `personal` is joined and has no existing `WorkspaceRelayRecord`, and unconditionally consumes
/// & clears local bootstrap endpoint fields + secret once joined.
pub(super) fn consume_or_promote_bootstrap_relay(
    personal: &unbezel_runtime::personal::PersonalSpace,
    relay_cfg: &mut crate::config::RelayConfig,
    secret: &mut RelaySecretStore,
) -> BootstrapRelayOutcome {
    if !personal.joined() || personal.is_blocked() {
        return BootstrapRelayOutcome {
            promoted: false,
            purged_local: false,
            error: None,
        };
    }
    if personal.workspace_relay().is_some() {
        let purged_local = clear_local_bootstrap_relay_fields(relay_cfg, secret);
        return BootstrapRelayOutcome {
            promoted: false,
            purged_local,
            error: None,
        };
    }
    if personal.is_initial_relay_sync_pending() {
        return BootstrapRelayOutcome {
            promoted: false,
            purged_local: false,
            error: None,
        };
    }
    let has_valid_custom = relay_cfg.mode == "custom"
        && relay_cfg.is_control_addr_valid()
        && relay_cfg.is_pin_valid()
        && secret.has_token();
    let has_official = relay_cfg.enabled && relay_cfg.mode == "official";
    if !has_valid_custom && !has_official {
        let purged_local = clear_local_bootstrap_relay_fields(relay_cfg, secret);
        return BootstrapRelayOutcome {
            promoted: false,
            purged_local,
            error: None,
        };
    }
    let input = WorkspaceRelayInput {
        enabled: relay_cfg.enabled,
        mode: relay_cfg.mode.clone(),
        control_addr: relay_cfg.control_addr.clone(),
        tls_sha256_pin: relay_cfg.tls_sha256_pin.clone(),
        node_name: relay_cfg.node_name.clone(),
        enable_p2p: relay_cfg.enable_p2p,
        bearer_token: secret.has_token().then(|| secret.bearer_token.clone()),
        clear_token: false,
    };
    match personal.seed_workspace_relay_if_absent(input) {
        Ok(true) => {
            let purged_local = clear_local_bootstrap_relay_fields(relay_cfg, secret);
            BootstrapRelayOutcome {
                promoted: true,
                purged_local,
                error: None,
            }
        }
        Ok(false) => {
            let purged_local = if personal.workspace_relay().is_some() {
                clear_local_bootstrap_relay_fields(relay_cfg, secret)
            } else {
                false
            };
            BootstrapRelayOutcome {
                promoted: false,
                purged_local,
                error: None,
            }
        }
        Err(err) => BootstrapRelayOutcome {
            promoted: false,
            purged_local: false,
            error: Some(err),
        },
    }
}

pub(super) fn should_trigger_metadata_sync(
    local_fp_lower: &str,
    remote_fp_lower: &str,
    synced_rev: Option<(u64, u64, u64)>,
    current_rev: (u64, u64, u64),
    dirty_retry: bool,
    elapsed_since_change: Duration,
) -> bool {
    if dirty_retry {
        return synced_rev != Some(current_rev) && elapsed_since_change >= METADATA_SYNC_DEBOUNCE;
    }
    match synced_rev {
        // Initial alignment when a WAN peer first comes online: deterministic lower fingerprint
        // dials to prevent simultaneous glare.
        None => local_fp_lower < remote_fp_lower,
        // Change-driven sync: either side pushes local or LAN-gossiped workspace edits after a
        // short debounce window so continuous canvas dragging does not dial mid-drag.
        Some(prev) => prev != current_rev && elapsed_since_change >= METADATA_SYNC_DEBOUNCE,
    }
}

pub(super) fn apply_probe_to_relay_status(
    status: &mut RelayStatusSnapshot,
    presence_connected: bool,
    affects_live: bool,
    report: &RelayProbeReport,
) {
    if !affects_live {
        return;
    }
    status.udp_rtt_ms = report.udp_ok.then_some(report.udp_rtt_ms).flatten();
    if report.tls_ok && report.auth_ok && report.udp_ok {
        if presence_connected {
            "ready".clone_into(&mut status.state);
            status.error = None;
        } else if matches!(status.state.as_str(), "udp_blocked" | "auth_failed") {
            "connecting".clone_into(&mut status.state);
            status.error = None;
        }
    } else if report.tls_ok && !report.auth_ok {
        "auth_failed".clone_into(&mut status.state);
        status.error = Some("账号认证失败，请核对访问凭据".to_owned());
    } else if report.tls_ok && report.auth_ok && !report.udp_ok {
        "udp_blocked".clone_into(&mut status.state);
        status.error = Some("控制面正常，但 UDP 转发探测失败".to_owned());
    }
}

pub(super) fn spawn_revoke_relay_circuit(endpoint: RelayControlEndpoint, circuit_id: u64) {
    tokio::spawn(async move {
        let _ = revoke_relay_circuit(&endpoint, circuit_id).await;
    });
}

pub(super) fn should_preempt_outbound_dial(
    manual: bool,
    existing: &InFlightDial,
    now: time::Instant,
) -> bool {
    manual
        && (!existing.replace
            || !existing.manual
            || existing.silent_metadata_sync
            || existing.rotation
            || now.saturating_duration_since(existing.started_at) >= RELAY_DIAL_PREEMPT_AGE)
}

pub(super) fn should_inbound_preempt_relay_dial(
    existing: &InFlightDial,
    inbound_circuit_id: u64,
    inbound_generation: u32,
    now: time::Instant,
) -> bool {
    if existing.circuit_id == Some(inbound_circuit_id) {
        return false;
    }
    if let Some(cur_gen) = existing.generation {
        if inbound_generation > cur_gen {
            return true;
        }
        if inbound_generation < cur_gen {
            return false;
        }
        return existing.silent_metadata_sync
            || !existing.manual
            || now.saturating_duration_since(existing.started_at) >= RELAY_DIAL_PREEMPT_AGE;
    }
    existing.silent_metadata_sync
        || now.saturating_duration_since(existing.started_at) >= RELAY_DIAL_PREEMPT_AGE
}

pub(super) const fn should_replace_relay_circuit(
    manual: bool,
    had_prior_failure: bool,
    ever_relayed: bool,
) -> bool {
    manual || had_prior_failure || ever_relayed
}

pub(super) const fn next_p2p_retry_delay_secs(failures: u32) -> u64 {
    match failures {
        0 => 45,
        1 => 120,
        n if n < P2P_MAX_FAST_FAILURES => 300,
        _ => P2P_LONG_RETRY_SECS,
    }
}

pub(super) fn format_relay_error(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("401") || lower.contains("403") || lower.contains("unauthorized") {
        "账号凭据无效或已过期，请在「设置 → 跨网连接」核对".to_owned()
    } else if lower.contains("waiting for peer") {
        "对端未应答中继握手（可能已离线或未启用跨网连接）".to_owned()
    } else if lower.contains("relay quic handshake timed out")
        || lower.contains("relay handshake timed out")
    {
        "中继 QUIC 握手超时（链路可能被丢包或中继旧电路未清理），请重试".to_owned()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_sync_trigger_avoids_glare_debounces_edits_and_prevents_ping_pong() {
        let fp_low = "0000000000000000000000000000000000000000000000000000000000000001";
        let fp_high = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        let rev1 = (3, 1, 1);
        let rev2 = (3, 2, 1);

        // 1. First appearance online (not dirty): only the lower fingerprint initiates to prevent glare.
        assert!(should_trigger_metadata_sync(
            fp_low,
            fp_high,
            None,
            rev1,
            false,
            Duration::ZERO
        ));
        assert!(!should_trigger_metadata_sync(
            fp_high,
            fp_low,
            None,
            rev1,
            false,
            Duration::from_secs(60)
        ));

        // 2. Once converged and sleeping at `rev1`, neither side dials back (zero ping-pong).
        assert!(!should_trigger_metadata_sync(
            fp_low,
            fp_high,
            Some(rev1),
            rev1,
            false,
            Duration::from_secs(60)
        ));
        assert!(!should_trigger_metadata_sync(
            fp_high,
            fp_low,
            Some(rev1),
            rev1,
            false,
            Duration::from_secs(60)
        ));

        // 3. When the higher-fingerprint peer edits layout (`rev2`), it waits for debounce,
        //    then pushes its change even though `fp_high > fp_low`.
        assert!(!should_trigger_metadata_sync(
            fp_high,
            fp_low,
            Some(rev1),
            rev2,
            false,
            Duration::from_millis(500)
        ));
        assert!(should_trigger_metadata_sync(
            fp_high,
            fp_low,
            Some(rev1),
            rev2,
            false,
            METADATA_SYNC_DEBOUNCE
        ));

        // 4. Explicit `dirty_retry == true` preserves retry eligibility on the higher-fingerprint
        //    peer even if `synced_rev` is `None`, and stops once `rev2` is confirmed.
        assert!(should_trigger_metadata_sync(
            fp_high,
            fp_low,
            None,
            rev2,
            true,
            METADATA_SYNC_DEBOUNCE
        ));
        assert!(!should_trigger_metadata_sync(
            fp_high,
            fp_low,
            Some(rev2),
            rev2,
            true,
            METADATA_SYNC_DEBOUNCE
        ));
    }

    #[test]
    fn secret_wrappers_never_leak_token_in_debug() {
        let tok = SecretRelayToken("tok_live_super_secret_12345".to_owned());
        let uri = SecretRelayUri(
            "unbezel-relay://168.107.59.157:44781?pin=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&token=tok_live_super_secret_12345"
                .to_owned(),
        );
        let tok_dbg = format!("{tok:?}");
        let uri_dbg = format!("{uri:?}");
        assert!(
            !tok_dbg.contains("tok_live_super_secret_12345"),
            "{tok_dbg}"
        );
        assert!(
            !uri_dbg.contains("tok_live_super_secret_12345"),
            "{uri_dbg}"
        );
        assert!(tok_dbg.contains("REDACTED"));
        assert!(uri_dbg.contains("REDACTED"));
    }

    #[test]
    fn format_relay_error_produces_clear_user_messages() {
        assert!(format_relay_error("HTTP 401 unauthorized").contains("凭据"));
        assert!(
            format_relay_error("timed out waiting for peer to bind on relay").contains("未应答")
        );
        assert!(format_relay_error("relay QUIC handshake timed out").contains("QUIC 握手超时"));
        assert!(format_relay_error("relay UDP path validation timed out").contains("UDP"));
        assert!(format_relay_error("InvalidCertificate(BadSignature)").contains("指纹"));
        assert!(format_relay_error("relay requires a trusted peer").contains("名册"));
    }

    #[test]
    fn outbound_dial_preemption_smart_replace_and_p2p_long_retry_behave_as_expected() {
        let now = time::Instant::now();
        let bg_sync = InFlightDial {
            dial_id: 1,
            started_at: now,
            manual: false,
            silent_metadata_sync: true,
            replace: false,
            rotation: false,
            circuit_id: Some(100),
            generation: Some(1),
            endpoint: None,
            pending_inbound_lease: None,
            abort_handle: None,
        };
        // Manual clicks / slide enters must immediately preempt silent background dials.
        assert!(should_preempt_outbound_dial(true, &bg_sync, now));
        assert!(!should_preempt_outbound_dial(false, &bg_sync, now));

        let fresh_manual = InFlightDial {
            dial_id: 2,
            started_at: now,
            manual: true,
            silent_metadata_sync: false,
            replace: true,
            rotation: false,
            circuit_id: Some(200),
            generation: Some(2),
            endpoint: None,
            pending_inbound_lease: None,
            abort_handle: None,
        };
        // Do not churn a brand-new manual replace=true dial within the preempt grace window.
        assert!(!should_preempt_outbound_dial(
            true,
            &fresh_manual,
            now + Duration::from_secs(1)
        ));
        assert!(should_preempt_outbound_dial(
            true,
            &fresh_manual,
            now + RELAY_DIAL_PREEMPT_AGE
        ));

        // Inbound preemption deduplicates same circuit, immediately adopts higher generation even
        // when < 3s old, and rejects stale lower generation SSEs.
        assert!(!should_inbound_preempt_relay_dial(
            &fresh_manual,
            200,
            2,
            now
        ));
        assert!(should_inbound_preempt_relay_dial(
            &fresh_manual,
            201,
            3,
            now
        ));
        assert!(!should_inbound_preempt_relay_dial(
            &fresh_manual,
            199,
            1,
            now
        ));
        // Even silent metadata sync dials MUST reject stale lower-generation SSEs so a delayed
        // gen-1 notification cannot abort a newer allocated gen-2 sync dial.
        let bg_sync_gen2 = InFlightDial {
            circuit_id: Some(102),
            generation: Some(2),
            ..bg_sync
        };
        assert!(!should_inbound_preempt_relay_dial(
            &bg_sync_gen2,
            101,
            1,
            now
        ));
        assert!(should_inbound_preempt_relay_dial(
            &bg_sync_gen2,
            103,
            3,
            now
        ));

        // Smart replace forces fresh circuits after any failure or prior relay session.
        assert!(!should_replace_relay_circuit(false, false, false));
        assert!(should_replace_relay_circuit(true, false, false));
        assert!(should_replace_relay_circuit(false, true, false));
        assert!(should_replace_relay_circuit(false, false, true));

        // P2P retry backoff caps at P2P_LONG_RETRY_SECS and never permanently gives up.
        assert_eq!(next_p2p_retry_delay_secs(0), 45);
        assert_eq!(next_p2p_retry_delay_secs(1), 120);
        assert_eq!(next_p2p_retry_delay_secs(2), 300);
        assert_eq!(next_p2p_retry_delay_secs(3), P2P_LONG_RETRY_SECS);
        assert_eq!(next_p2p_retry_delay_secs(10), P2P_LONG_RETRY_SECS);
    }

    #[test]
    fn probe_status_updates_only_active_endpoint_and_recovers_from_udp_blocked() {
        let mut status = RelayStatusSnapshot {
            state: "ready".to_owned(),
            tls_rtt_ms: Some(18.0),
            udp_rtt_ms: Some(25.0),
            error: None,
            online_peer_count: 1,
        };

        // 1. Probing an unsaved draft endpoint MUST NOT overwrite live status or RTT.
        let draft_fail = RelayProbeReport {
            tls_ok: true,
            auth_ok: false,
            udp_ok: false,
            tls_rtt_ms: Some(90.0),
            udp_rtt_ms: None,
            udp_addr: None,
            error: Some("HTTP 401".to_owned()),
        };
        apply_probe_to_relay_status(&mut status, true, false, &draft_fail);
        assert_eq!(status.state, "ready");
        assert_eq!(status.udp_rtt_ms, Some(25.0));
        assert!(status.error.is_none());

        // 2. Failing UDP probe against the active saved endpoint transitions to `udp_blocked`.
        let active_udp_fail = RelayProbeReport {
            tls_ok: true,
            auth_ok: true,
            udp_ok: false,
            tls_rtt_ms: Some(20.0),
            udp_rtt_ms: None,
            udp_addr: Some("168.107.59.157:44780".to_owned()),
            error: Some("UDP timeout".to_owned()),
        };
        apply_probe_to_relay_status(&mut status, true, true, &active_udp_fail);
        assert_eq!(status.state, "udp_blocked");
        assert_eq!(status.udp_rtt_ms, None);
        assert!(status.error.is_some());

        // 3. Re-probing after fixing UDP recovers `udp_blocked` -> `ready`, clears stale error, updates RTT.
        let active_ok = RelayProbeReport {
            tls_ok: true,
            auth_ok: true,
            udp_ok: true,
            tls_rtt_ms: Some(19.0),
            udp_rtt_ms: Some(34.5),
            udp_addr: Some("168.107.59.157:44780".to_owned()),
            error: None,
        };
        apply_probe_to_relay_status(&mut status, true, true, &active_ok);
        assert_eq!(status.state, "ready");
        assert_eq!(status.udp_rtt_ms, Some(34.5));
        assert!(status.error.is_none());

        // 4. When presence is not yet connected, a passing probe clears `udp_blocked` back to `connecting`.
        apply_probe_to_relay_status(&mut status, false, true, &active_udp_fail);
        assert_eq!(status.state, "udp_blocked");
        apply_probe_to_relay_status(&mut status, false, true, &active_ok);
        assert_eq!(status.state, "connecting");
        assert_eq!(status.udp_rtt_ms, Some(34.5));
        assert!(status.error.is_none());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn relay_node_config_completes_public_relay_and_sse_lease_handshake() {
        use std::net::{Ipv4Addr, SocketAddr};

        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform,
        };
        use unbezel_relay::{DynamicConfig, RelayServer, ServerConfig, TlsMode};
        use unbezel_transport::{NodeIdentity, QuicNode, TrustStore};

        let token = "app_relay_node_regression_tok_1";
        let server = RelayServer::start(ServerConfig {
            udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            public_host: Some("127.0.0.1".to_owned()),
            control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            metrics_listen: None,
            workers: 1,
            dynamic: DynamicConfig::default(),
            default_ttl_secs: 300,
            admin_token: Some("admin_regression_tok".to_owned()),
            account_tokens: vec![(1, token.to_owned())],
            tls: TlsMode::SelfSignedEphemeral {
                sans: vec!["127.0.0.1".to_owned(), "localhost".to_owned()],
            },
        })
        .await
        .expect("start local relay server");

        let endpoint = RelayControlEndpoint {
            control_addr: server.control_addr().to_string(),
            bearer_token: token.to_owned(),
            tls_sha256_pin: server.tls_sha256_hex().to_owned(),
        };

        let id_a = NodeIdentity::generate("relay-node-a").expect("id a");
        let id_b = NodeIdentity::generate("relay-node-b").expect("id b");
        let fp_a = id_a.fingerprint();
        let fp_b = id_b.fingerprint();

        // Mirror BackendState's exact TrustStore + sync_approved_codes + relay_node_quic_config.
        let trust_a = TrustStore::allow_pairing_tofu();
        trust_a.sync_approved_codes([fp_b.full_hex()]);
        let trust_b = TrustStore::allow_pairing_tofu();
        trust_b.sync_approved_codes([fp_a.full_hex()]);

        let dev = |name: &str| {
            DeviceInfo::new(
                DeviceId::new(name),
                name,
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let cfg = BackendState::relay_node_quic_config();
        assert!(cfg.accept_personal_links);
        assert!(cfg.require_signed_links);
        assert!(!cfg.accept_table_links);

        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev("relay-node-a"),
            id_a,
            trust_a,
            cfg.clone(),
        )
        .expect("bind node a");
        let node_b = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev("relay-node-b"),
            id_b,
            trust_b,
            cfg,
        )
        .expect("bind node b");

        let (handle_b, mut rx_b) = RelayPresenceClient::spawn(endpoint.clone(), fp_b);
        // Wait until B is subscribed to /v1/events before A dials.
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = rx_b.recv().await {
                if matches!(ev, RelayPresenceEvent::Connected { .. }) {
                    break;
                }
            }
        })
        .await
        .expect("B SSE connected");

        let dial_a = tokio::spawn({
            let node_a = node_a.clone();
            let endpoint = endpoint.clone();
            async move {
                node_a
                    .resume_via_public_relay(
                        &endpoint,
                        fp_b,
                        Some(60),
                        true,
                        Duration::from_secs(10),
                    )
                    .await
            }
        });

        let lease_b = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx_b.recv().await {
                    Some(RelayPresenceEvent::IncomingRendezvous {
                        peer_fp,
                        purpose,
                        lease,
                    }) if peer_fp.eq_ignore_ascii_case(&fp_a.full_hex())
                        && purpose == "control" =>
                    {
                        break lease;
                    }
                    Some(_) => {}
                    None => panic!("B presence stream closed before incoming_rendezvous"),
                }
            }
        })
        .await
        .expect("B received incoming_rendezvous");

        let (res_a, res_b) = tokio::join!(
            dial_a,
            node_b.resume_via_relay_lease(&lease_b, fp_a, Duration::from_secs(10)),
        );
        let (sess_a, _) = res_a.expect("join a").expect("A relay handshake succeeded");
        let (sess_b, _) = res_b.expect("B relay handshake succeeded");

        assert!(sess_a.via_relay());
        assert!(sess_b.via_relay());
        assert_eq!(sess_a.personal_link(), Some(PersonalLink::Resume));
        assert_eq!(sess_b.personal_link(), Some(PersonalLink::Resume));
        assert_eq!(sess_a.remote_fingerprint(), fp_b);
        assert_eq!(sess_b.remote_fingerprint(), fp_a);

        sess_a.close("test done");
        sess_b.close("test done");
        node_a.close("test done");
        node_b.close("test done");
        handle_b.stop();
        server.shutdown().await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn relay_server_shared_udp_stun_enables_p2p_direct_wan_upgrade() {
        use std::net::{Ipv4Addr, SocketAddr};

        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform,
        };
        use unbezel_relay::{DynamicConfig, RelayServer, ServerConfig, TlsMode};
        use unbezel_transport::{NodeIdentity, QuicNode, TrustStore};

        let server = RelayServer::start(ServerConfig {
            udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            public_host: Some("127.0.0.1".to_owned()),
            control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            metrics_listen: None,
            workers: 1,
            dynamic: DynamicConfig::default(),
            default_ttl_secs: 300,
            admin_token: Some("admin_p2p_test_tok".to_owned()),
            account_tokens: vec![(1, "p2p_account_test_tok_1".to_owned())],
            tls: TlsMode::SelfSignedEphemeral {
                sans: vec!["127.0.0.1".to_owned()],
            },
        })
        .await
        .expect("start relay server with STUN");
        let relay_udp = server.udp_addrs()[0];

        let id_a = NodeIdentity::generate("p2p-app-a").unwrap();
        let id_b = NodeIdentity::generate("p2p-app-b").unwrap();
        let fp_a = id_a.fingerprint();
        let fp_b = id_b.fingerprint();
        let trust_a = TrustStore::allow_pairing_tofu();
        trust_a.sync_approved_codes([fp_b.full_hex()]);
        let trust_b = TrustStore::allow_pairing_tofu();
        trust_b.sync_approved_codes([fp_a.full_hex()]);
        let dev = |name: &str| {
            DeviceInfo::new(
                DeviceId::new(name),
                name,
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let cfg = BackendState::relay_node_quic_config();
        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev("p2p-app-a"),
            id_a,
            trust_a,
            cfg.clone(),
        )
        .unwrap();
        let node_b = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev("p2p-app-b"),
            id_b,
            trust_b,
            cfg,
        )
        .unwrap();

        let token = generate_p2p_punch_token().unwrap();
        let disc_opts = P2pDiscoveryOptions {
            stun_timeout: P2P_STUN_TIMEOUT,
            ..P2pDiscoveryOptions::default()
        };
        let (res_a, res_b) = tokio::join!(
            P2pPathBundle::prepare(relay_udp, token, &disc_opts),
            P2pPathBundle::prepare(relay_udp, token, &disc_opts),
        );
        let bundle_a = res_a.expect("STUN A via relay UDP");
        let bundle_b = res_b.expect("STUN B via relay UDP");
        let wire_a = bundle_a.wire_candidates();
        let wire_b = bundle_b.wire_candidates();
        let (role_a, role_b) = if fp_a.0 < fp_b.0 {
            (PunchRole::Initiator, PunchRole::Responder)
        } else {
            (PunchRole::Responder, PunchRole::Initiator)
        };
        let punch_opts = P2pPunchOptions {
            overall_timeout: P2P_PUNCH_TIMEOUT,
            ..P2pPunchOptions::default()
        };
        let (sess_a, sess_b) = tokio::join!(
            async {
                let punched = bundle_a.race_punch(&wire_b, role_a, &punch_opts).await?;
                node_a
                    .resume_via_punched_path(punched, fp_b, P2P_HANDSHAKE_TIMEOUT)
                    .await
            },
            async {
                let punched = bundle_b.race_punch(&wire_a, role_b, &punch_opts).await?;
                node_b
                    .resume_via_punched_path(punched, fp_a, P2P_HANDSHAKE_TIMEOUT)
                    .await
            },
        );
        let sess_a = sess_a.expect("P2P QUIC A");
        let sess_b = sess_b.expect("P2P QUIC B");
        assert_eq!(sess_a.connection_path(), ConnectionPath::DirectWan);
        assert_eq!(sess_b.connection_path(), ConnectionPath::DirectWan);
        assert!(!sess_a.via_relay());
        assert!(sess_a.connection_path().is_p2p_wan());

        let stats = server.shutdown().await;
        assert!(stats.total.stun_requests >= 2);
        sess_a.close("test done");
        sess_b.close("test done");
        node_a.close("test done");
        node_b.close("test done");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn same_relay_discovery_and_cross_relay_pair_promotes_workspace_relay() {
        use std::net::{Ipv4Addr, SocketAddr};

        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform,
        };
        use unbezel_relay::{DynamicConfig, RelayServer, ServerConfig, TlsMode};
        use unbezel_runtime::personal::PersonalSpace;
        use unbezel_transport::{NodeIdentity, QuicNode, TrustStore};

        let tok_acc1 = "pair_acc1_secret_token_xyz987".to_owned();
        let tok_acc2 = "pair_acc2_other_tenant_token".to_owned();
        let server = RelayServer::start(ServerConfig {
            udp_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            public_host: Some("127.0.0.1".to_owned()),
            control_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            metrics_listen: None,
            workers: 1,
            dynamic: DynamicConfig::default(),
            default_ttl_secs: 300,
            admin_token: Some("admin_pair_test_tok".to_owned()),
            account_tokens: vec![(1, tok_acc1.clone()), (2, tok_acc2.clone())],
            tls: TlsMode::SelfSignedEphemeral {
                sans: vec!["127.0.0.1".to_owned()],
            },
        })
        .await
        .expect("start relay server");

        let control_addr = server.control_addr().to_string();
        let pin = server.tls_sha256_hex().to_owned();
        let ep1 = RelayControlEndpoint {
            control_addr: control_addr.clone(),
            bearer_token: tok_acc1.clone(),
            tls_sha256_pin: pin.clone(),
        };
        let ep2 = RelayControlEndpoint {
            control_addr: control_addr.clone(),
            bearer_token: tok_acc2,
            tls_sha256_pin: pin.clone(),
        };

        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let id_a = NodeIdentity::generate("home-mac").unwrap();
        let id_b = NodeIdentity::generate("office-win").unwrap();
        let id_stranger = NodeIdentity::generate("stranger-box").unwrap();
        let fp_a = id_a.fingerprint();
        let fp_b = id_b.fingerprint();
        let fp_stranger = id_stranger.fingerprint();

        let space_a =
            PersonalSpace::open(dir_a.path().join("personal-space-v1.json"), id_a.clone()).unwrap();
        let space_b =
            PersonalSpace::open(dir_b.path().join("personal-space-v1.json"), id_b.clone()).unwrap();

        let card_a = RelayDiscoveryCard {
            device_id: "home-mac".to_owned(),
            name: "Home Mac".to_owned(),
            platform: "macos".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            app_version: APP_VERSION.to_owned(),
            supports_tables: true,
            discoverable: true,
        };
        let card_b = RelayDiscoveryCard {
            device_id: "office-win".to_owned(),
            name: "Office Win".to_owned(),
            platform: "windows".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            app_version: APP_VERSION.to_owned(),
            supports_tables: true,
            discoverable: true,
        };
        let card_s = RelayDiscoveryCard {
            device_id: "stranger-box".to_owned(),
            name: "Stranger".to_owned(),
            platform: "linux".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            app_version: APP_VERSION.to_owned(),
            supports_tables: true,
            discoverable: true,
        };

        let (handle_a, mut rx_a) =
            RelayPresenceClient::spawn_with_card(ep1.clone(), fp_a, Some(card_a));
        let (handle_b, mut rx_b) =
            RelayPresenceClient::spawn_with_card(ep1.clone(), fp_b, Some(card_b));
        let (handle_s, _rx_s) =
            RelayPresenceClient::spawn_with_card(ep2, fp_stranger, Some(card_s));

        // Wait until A sees B online on account 1 and verify account 2 stranger never leaks.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(RelayPresenceEvent::OnlinePeers(fps)) = rx_a.recv().await
                    && fps.iter().any(|f| f.eq_ignore_ascii_case(&fp_b.full_hex()))
                {
                    assert!(
                        !fps.iter()
                            .any(|f| f.eq_ignore_ascii_case(&fp_stranger.full_hex())),
                        "different relay account must never appear in online peers"
                    );
                    break;
                }
            }
        })
        .await
        .expect("A discovered B on same relay");

        let meta_on_a = handle_a.online_peers_meta();
        assert!(meta_on_a.iter().any(|p| {
            p.fingerprint.eq_ignore_ascii_case(&fp_b.full_hex())
                && p.card
                    .as_ref()
                    .is_some_and(|c| c.discoverable && c.device_id == "office-win")
        }));

        // Bind relay QUIC nodes with strict PinnedOnly trust stores (zero pre-existing pins)
        // to prove per-session pinned `PersonalLink::Pair` works across relay without global TOFU!
        let dev = |name: &str, plat: Platform| {
            DeviceInfo::new(
                DeviceId::new(name),
                name,
                plat,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let dev_a = dev("home-mac", Platform::MacOs);
        let dev_b = dev("office-win", Platform::Windows);
        let cfg = BackendState::relay_node_quic_config();
        let node_a = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_a.clone(),
            id_a,
            TrustStore::pinned_only(),
            cfg.clone(),
        )
        .unwrap();
        let node_b = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_b.clone(),
            id_b,
            TrustStore::pinned_only(),
            cfg,
        )
        .unwrap();

        let ep1_dial = ep1.clone();
        let outbound_a = tokio::spawn(async move {
            let lease_a = rendezvous_pair_via_relay(&ep1_dial, fp_a, fp_b, Some(120), true).await?;
            node_a
                .connect_via_relay_lease(
                    &lease_a,
                    fp_b,
                    PersonalLink::Pair,
                    Duration::from_secs(10),
                )
                .await
                .map(|(s, info)| (node_a, s, info))
        });

        let lease_b = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(RelayPresenceEvent::IncomingRendezvous {
                    peer_fp,
                    purpose,
                    lease,
                }) = rx_b.recv().await
                    && purpose == "pair"
                    && peer_fp.eq_ignore_ascii_case(&fp_a.full_hex())
                {
                    return lease;
                }
            }
        })
        .await
        .expect("B received purpose=pair incoming rendezvous");

        let (res_a, res_b) = tokio::join!(
            outbound_a,
            node_b.connect_via_relay_lease(
                &lease_b,
                fp_a,
                PersonalLink::Pair,
                Duration::from_secs(10),
            ),
        );
        let (node_a, sess_a, _) = res_a.unwrap().expect("A pair relay session");
        let (sess_b, _) = res_b.expect("B pair relay session");
        assert_eq!(sess_a.personal_link(), Some(PersonalLink::Pair));
        assert_eq!(sess_b.personal_link(), Some(PersonalLink::Pair));

        // Simulate human approval on B (`admit` on both sides) + bootstrap relay promotion on A.
        let (adm_a, adm_b) = tokio::join!(
            space_a.admit(&sess_a, &dev_a),
            space_b.admit(&sess_b, &dev_b)
        );
        adm_a.expect("A admit succeeded");
        adm_b.expect("B admit succeeded");
        assert!(space_a.joined() && space_b.joined());

        // Seed workspace relay on A (bootstrap promotion) and verify `PersonalSpace::follow`
        // gossips the signed record + verified secret over the live relayed mTLS stream to B!
        let seeded = space_a
            .seed_workspace_relay_if_absent(WorkspaceRelayInput {
                enabled: true,
                mode: "custom".to_owned(),
                control_addr: control_addr.clone(),
                tls_sha256_pin: pin.clone(),
                node_name: "Tokyo Self-Hosted".to_owned(),
                enable_p2p: true,
                bearer_token: Some(tok_acc1.clone()),
                clear_token: false,
            })
            .expect("seed workspace relay on A");
        assert!(seeded);

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if space_b.workspace_relay_endpoint().as_ref() == Some(&ep1) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("B automatically inherited workspace relay config + verified secret");

        let ws_b = space_b.workspace_relay().unwrap();
        assert!(ws_b.enabled);
        assert!(ws_b.has_token);
        assert_eq!(ws_b.node_name, "Tokyo Self-Hosted");

        let disk_json_b =
            std::fs::read_to_string(dir_b.path().join("personal-space-v1.json")).unwrap();
        assert!(
            !disk_json_b.contains(&tok_acc1),
            "personal-space-v1.json must never contain plaintext bearer token"
        );

        sess_a.close("test done");
        sess_b.close("test done");
        node_a.close("test done");
        node_b.close("test done");
        handle_a.stop();
        handle_b.stop();
        handle_s.stop();
        server.shutdown().await;
    }

    async fn loopback_pair_sessions(
        id_left: &unbezel_transport::NodeIdentity,
        dev_left: &unbezel_proto::DeviceInfo,
        id_right: &unbezel_transport::NodeIdentity,
        dev_right: &unbezel_proto::DeviceInfo,
    ) -> (
        unbezel_transport::QuicNode,
        unbezel_transport::QuicNode,
        PeerSession,
        PeerSession,
    ) {
        use std::net::{Ipv4Addr, SocketAddr};
        use unbezel_transport::{QuicConfig, QuicNode, TrustStore};

        let server_cfg = QuicConfig {
            require_signed_links: true,
            accept_personal_links: true,
            accept_table_links: false,
            ..QuicConfig::mesh()
        };
        let client_cfg = QuicConfig {
            require_signed_links: true,
            ..QuicConfig::mesh()
        };
        let node_right = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_right.clone(),
            id_right.clone(),
            TrustStore::allow_pairing_tofu(),
            server_cfg,
        )
        .unwrap();
        let addr_right = node_right.local_addr().unwrap();
        let node_left = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            dev_left.clone(),
            id_left.clone(),
            TrustStore::allow_pairing_tofu(),
            client_cfg,
        )
        .unwrap();

        let (sess_left, sess_right) = tokio::join!(
            node_left.connect_personal(addr_right, PersonalLink::Pair),
            async {
                node_right
                    .accept()
                    .await
                    .expect("listener open")
                    .expect("accept ok")
            }
        );
        (
            node_left,
            node_right,
            sess_left.expect("connect_personal ok"),
            sess_right,
        )
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn bootstrap_relay_consumed_on_promotion_and_purged_on_leave_no_leak() {
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform,
        };
        use unbezel_runtime::personal::PersonalSpace;
        use unbezel_transport::NodeIdentity;

        let dir_a = tempfile::tempdir().unwrap();
        let dir_peer_a = tempfile::tempdir().unwrap();
        let dir_peer_b = tempfile::tempdir().unwrap();

        let id_a = NodeIdentity::generate("roaming-mac").unwrap();
        let id_peer_a = NodeIdentity::generate("space-a-win").unwrap();
        let id_peer_b = NodeIdentity::generate("space-b-linux").unwrap();

        let mk_dev = |name: &str, plat: Platform| {
            DeviceInfo::new(
                DeviceId::new(name),
                name,
                plat,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let dev_a = mk_dev("roaming-mac", Platform::MacOs);
        let dev_peer_a = mk_dev("space-a-win", Platform::Windows);
        let dev_peer_b = mk_dev("space-b-linux", Platform::Linux);

        let space_a =
            PersonalSpace::open(dir_a.path().join("personal-space-v1.json"), id_a.clone()).unwrap();
        let space_peer_a = PersonalSpace::open(
            dir_peer_a.path().join("personal-space-v1.json"),
            id_peer_a.clone(),
        )
        .unwrap();
        let space_peer_b = PersonalSpace::open(
            dir_peer_b.path().join("personal-space-v1.json"),
            id_peer_b.clone(),
        )
        .unwrap();

        // 1. Pre-join bootstrap relay configured on device A (persisted in relay-secret.json).
        let tok_a = "tok_space_a_must_never_leak_to_b";
        let pin_a = "aa".repeat(32);
        let secret_path_a = RelaySecretStore::path_in(dir_a.path());
        let mut relay_cfg_a = crate::config::RelayConfig {
            enabled: false, // Even when `enabled == false`, bootstrap promotion promotes valid config!
            mode: "custom".to_owned(),
            control_addr: "198.51.100.10:44781".to_owned(),
            tls_sha256_pin: pin_a.clone(),
            node_name: "Workspace-A-Relay".to_owned(),
            on_demand_only: true,
            sync_clipboard_over_wan: true,
            auto_upgrade_lan: false,
            enable_p2p: true,
        };
        let mut secret_a = RelaySecretStore {
            bearer_token: tok_a.to_owned(),
        };
        secret_a.save_to(&secret_path_a).unwrap();
        assert!(secret_path_a.is_file());

        // 2. Pair device A into Workspace A; post-`admit()` promotion seeds Workspace A AND
        //    consumes/deletes local bootstrap fields + `relay-secret.json` while keeping local prefs.
        let (n1, n2, s_a, s_pa) =
            loopback_pair_sessions(&id_a, &dev_a, &id_peer_a, &dev_peer_a).await;
        let (r1, r2) = tokio::join!(
            space_a.admit(&s_a, &dev_a),
            space_peer_a.admit(&s_pa, &dev_peer_a),
        );
        r1.unwrap();
        r2.unwrap();

        let outcome = consume_or_promote_bootstrap_relay(&space_a, &mut relay_cfg_a, &mut secret_a);
        if outcome.purged_local {
            secret_a.save_to(&secret_path_a).unwrap();
        }
        assert!(outcome.promoted);
        assert!(outcome.purged_local);
        assert_eq!(
            space_a.workspace_relay_secret().as_deref(),
            Some(tok_a),
            "Workspace A must hold the promoted secret"
        );
        assert!(relay_cfg_a.control_addr.is_empty());
        assert!(relay_cfg_a.tls_sha256_pin.is_empty());
        assert!(relay_cfg_a.node_name.is_empty());
        assert!(!relay_cfg_a.enabled);
        assert!(
            relay_cfg_a.on_demand_only,
            "machine-local on_demand_only preserved"
        );
        assert!(
            !relay_cfg_a.auto_upgrade_lan,
            "machine-local auto_upgrade_lan preserved"
        );
        assert!(!secret_a.has_token());
        assert!(
            !secret_path_a.exists(),
            "relay-secret.json must be deleted once consumed into PersonalSpace"
        );

        s_a.close("leave space A");
        s_pa.close("leave space A");
        n1.close("leave space A");
        n2.close("leave space A");

        // 3. Leave Workspace A -> purge local fallback relay state, then pair into fresh Workspace B.
        space_a.leave().unwrap();
        let _ = clear_local_bootstrap_relay_fields(&mut relay_cfg_a, &mut secret_a);
        secret_a.save_to(&secret_path_a).unwrap();
        assert!(!space_a.joined());
        assert!(space_a.workspace_relay().is_none());
        assert!(space_a.workspace_relay_secret().is_none());

        let (n3, n4, s_a2, s_pb) =
            loopback_pair_sessions(&id_a, &dev_a, &id_peer_b, &dev_peer_b).await;
        let (r3, r4) = tokio::join!(
            space_a.admit(&s_a2, &dev_a),
            space_peer_b.admit(&s_pb, &dev_peer_b),
        );
        r3.unwrap();
        r4.unwrap();

        let outcome_b =
            consume_or_promote_bootstrap_relay(&space_a, &mut relay_cfg_a, &mut secret_a);
        assert!(!outcome_b.promoted);
        assert!(
            space_a.workspace_relay().is_none(),
            "Workspace B must NOT inherit Workspace A's relay config"
        );
        assert!(
            space_a.workspace_relay_secret().is_none(),
            "Workspace B must NOT inherit Workspace A's bearer token"
        );
        assert!(space_peer_b.workspace_relay().is_none());
        assert!(space_peer_b.workspace_relay_secret().is_none());

        s_a2.close("done");
        s_pb.close("done");
        n3.close("done");
        n4.close("done");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn post_admit_bootstrap_promotion_preserves_existing_workspace_relay() {
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform,
        };
        use unbezel_runtime::personal::PersonalSpace;
        use unbezel_transport::NodeIdentity;

        // Deterministically choose identities so `newcomer` has a HIGHER fingerprint hex than
        // `founder`, meaning a premature mid-handshake `counter = 1` seed from `newcomer` would
        // win `(1, writer_newcomer) > (1, writer_founder)` if promotion ran before `RelaySync`!
        let mut ids = [
            NodeIdentity::generate("cand-1").unwrap(),
            NodeIdentity::generate("cand-2").unwrap(),
        ];
        ids.sort_by_key(|id| id.fingerprint().full_hex());
        let [id_founder, id_newcomer] = ids;
        assert!(id_newcomer.fingerprint().full_hex() > id_founder.fingerprint().full_hex());
        let id_member2 = NodeIdentity::generate("existing-peer").unwrap();

        let mk_dev = |name: &str, plat: Platform| {
            DeviceInfo::new(
                DeviceId::new(name),
                name,
                plat,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let dev_founder = mk_dev("founder-mac", Platform::MacOs);
        let dev_member2 = mk_dev("existing-win", Platform::Windows);
        let dev_newcomer = mk_dev("newcomer-linux", Platform::Linux);

        let dir_founder = tempfile::tempdir().unwrap();
        let dir_member2 = tempfile::tempdir().unwrap();
        let dir_newcomer = tempfile::tempdir().unwrap();

        let space_founder = PersonalSpace::open(
            dir_founder.path().join("personal-space-v1.json"),
            id_founder.clone(),
        )
        .unwrap();
        let space_member2 = PersonalSpace::open(
            dir_member2.path().join("personal-space-v1.json"),
            id_member2.clone(),
        )
        .unwrap();
        let space_newcomer = PersonalSpace::open(
            dir_newcomer.path().join("personal-space-v1.json"),
            id_newcomer.clone(),
        )
        .unwrap();

        // 1. Form existing Workspace A (`founder` + `member2`) and configure `counter = 1` relay R1.
        let (n1, n2, s_f, s_m2) =
            loopback_pair_sessions(&id_founder, &dev_founder, &id_member2, &dev_member2).await;
        let (r1, r2) = tokio::join!(
            space_founder.admit(&s_f, &dev_founder),
            space_member2.admit(&s_m2, &dev_member2),
        );
        r1.unwrap();
        r2.unwrap();
        s_f.close("setup done");
        s_m2.close("setup done");
        n1.close("setup done");
        n2.close("setup done");

        let pin_r1 = "11".repeat(32);
        let tok_r1 = "tok_existing_workspace_r1_authoritative";
        space_founder
            .set_workspace_relay(WorkspaceRelayInput {
                enabled: true,
                mode: "custom".to_owned(),
                control_addr: "198.51.100.10:44781".to_owned(),
                tls_sha256_pin: pin_r1.clone(),
                node_name: "Authoritative-R1".to_owned(),
                enable_p2p: true,
                bearer_token: Some(tok_r1.to_owned()),
                clear_token: false,
            })
            .unwrap();
        assert_eq!(space_founder.workspace_relay().unwrap().counter, 1);

        // 2. Newcomer N has a DIFFERENT local bootstrap relay R2 on disk before pairing into Workspace A.
        let secret_path_n = RelaySecretStore::path_in(dir_newcomer.path());
        let mut relay_cfg_n = crate::config::RelayConfig {
            enabled: true,
            mode: "custom".to_owned(),
            control_addr: "203.0.113.99:44781".to_owned(),
            tls_sha256_pin: "22".repeat(32),
            node_name: "Newcomer-Stale-R2".to_owned(),
            ..crate::config::RelayConfig::default()
        };
        let mut secret_n = RelaySecretStore {
            bearer_token: "tok_newcomer_r2_should_be_discarded".to_owned(),
        };
        secret_n.save_to(&secret_path_n).unwrap();

        // 3. Pair Newcomer N into Workspace A (`admit()` completes initial `RelaySync` BEFORE
        //    `finalize_post_admit_bootstrap_relay()` runs!).
        let (n3, n4, s_new, s_f2) =
            loopback_pair_sessions(&id_newcomer, &dev_newcomer, &id_founder, &dev_founder).await;
        let (r3, r4) = tokio::join!(
            space_newcomer.admit(&s_new, &dev_newcomer),
            space_founder.admit(&s_f2, &dev_founder),
        );
        r3.unwrap();
        r4.unwrap();

        let outcome_n =
            consume_or_promote_bootstrap_relay(&space_newcomer, &mut relay_cfg_n, &mut secret_n);
        if outcome_n.purged_local {
            secret_n.save_to(&secret_path_n).unwrap();
        }
        assert!(
            !outcome_n.promoted,
            "newcomer must NOT promote R2 when existing workspace already delivered R1"
        );
        assert!(outcome_n.purged_local);
        assert!(!secret_path_n.exists());
        assert!(!secret_n.has_token());
        assert!(relay_cfg_n.control_addr.is_empty());

        let ws_founder = space_founder.workspace_relay().unwrap();
        let ws_newcomer = space_newcomer.workspace_relay().unwrap();
        assert_eq!(ws_founder.control_addr, "198.51.100.10:44781");
        assert_eq!(ws_founder.node_name, "Authoritative-R1");
        assert_eq!(ws_newcomer.control_addr, "198.51.100.10:44781");
        assert_eq!(ws_newcomer.node_name, "Authoritative-R1");
        assert_eq!(
            space_newcomer.workspace_relay_secret().as_deref(),
            Some(tok_r1)
        );
        assert_eq!(
            space_founder.workspace_relay_secret().as_deref(),
            Some(tok_r1)
        );

        s_new.close("done");
        s_f2.close("done");
        n3.close("done");
        n4.close("done");
    }

    #[tokio::test]
    async fn failed_bootstrap_promotion_preserves_local_credentials_and_empty_save_overwrites_before_unlink()
     {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let id_a = unbezel_transport::NodeIdentity::generate("DesktopMigA").unwrap();
        let id_b = unbezel_transport::NodeIdentity::generate("DesktopMigB").unwrap();
        let dev_a = unbezel_proto::DeviceInfo::new(
            DeviceId::new("DesktopMigA"),
            "DesktopMigA",
            unbezel_proto::Platform::MacOs,
            unbezel_proto::DeviceRole::Control,
            unbezel_proto::DisplaySpec::from_diagonal_inches(1440, 900, 14.0, 1.0),
            unbezel_proto::DeviceCapabilities::desktop_full(),
        );
        let dev_b = unbezel_proto::DeviceInfo::new(
            DeviceId::new("DesktopMigB"),
            "DesktopMigB",
            unbezel_proto::Platform::Windows,
            unbezel_proto::DeviceRole::Control,
            unbezel_proto::DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            unbezel_proto::DeviceCapabilities::desktop_full(),
        );
        let space_a = unbezel_runtime::personal::PersonalSpace::open(
            dir_a.path().join("space.json"),
            id_a.clone(),
        )
        .unwrap();
        let space_b = unbezel_runtime::personal::PersonalSpace::open(
            dir_b.path().join("space.json"),
            id_b.clone(),
        )
        .unwrap();
        let (n1, n2, sa, sb) = loopback_pair_sessions(&id_a, &dev_a, &id_b, &dev_b).await;
        let (ra, rb) = tokio::join!(space_a.admit(&sa, &dev_a), space_b.admit(&sb, &dev_b));
        ra.unwrap();
        rb.unwrap();

        // Oversized (> 4096 bytes) token causes `seed_workspace_relay_if_absent` to return `Err`:
        // `consume_or_promote_bootstrap_relay` MUST preserve local credentials rather than wiping them!
        let mut relay_cfg = crate::config::RelayConfig {
            enabled: true,
            mode: "custom".to_owned(),
            control_addr: "198.51.100.55:44781".to_owned(),
            tls_sha256_pin: "44".repeat(32),
            node_name: "PreserveOnErr".to_owned(),
            ..crate::config::RelayConfig::default()
        };
        let oversized_tok = "t".repeat(5000);
        let mut secret = RelaySecretStore {
            bearer_token: oversized_tok.clone(),
        };
        let outcome = consume_or_promote_bootstrap_relay(&space_a, &mut relay_cfg, &mut secret);
        assert!(!outcome.promoted);
        assert!(
            !outcome.purged_local,
            "failed promotion must not purge working local credentials"
        );
        assert!(outcome.error.is_some());
        assert_eq!(relay_cfg.control_addr, "198.51.100.55:44781");
        assert_eq!(secret.bearer_token, oversized_tok);

        // Saving an empty `RelaySecretStore` overwrites before removing so no token remains on disk.
        let secret_file = RelaySecretStore::path_in(dir_a.path());
        RelaySecretStore {
            bearer_token: "to-be-wiped".to_owned(),
        }
        .save_to(&secret_file)
        .unwrap();
        assert!(secret_file.is_file());
        RelaySecretStore::default().save_to(&secret_file).unwrap();
        assert!(!secret_file.exists());

        sa.close("done");
        sb.close("done");
        n1.close("done");
        n2.close("done");
    }
}
