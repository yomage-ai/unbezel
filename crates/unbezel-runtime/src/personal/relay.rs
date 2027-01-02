//! Workspace-scoped relay profile CRDT and digest-bound `0600` bearer secret store.
//!
//! Security invariants:
//! - [`WorkspaceRelayRecord`] carries only non-secret endpoint metadata and an optional 64-hex
//!   BLAKE3 digest (`token_blake3`) signed with Ed25519 under `"unbezel/workspace-relay/v1"`.
//!   Plaintext `bearer_token` NEVER enters `WorkspaceRelayRecord` or `personal-space-v1.json`.
//! - Plaintext `bearer_token` is persisted exclusively in a sibling `workspace-relay-secret.json`
//!   via `write_atomic_with` enforcing Unix mode `0o600` strictly before writing bytes, and is
//!   verified against `blake3(token) == token_blake3` both on disk load and on mTLS ingest.
//! - Removed or stale-admission members cannot author or override [`WorkspaceRelayRecord`].

use std::{
    fmt,
    io::Write,
    net::Ipv6Addr,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use unbezel_transport::{NodeIdentity, RelayControlEndpoint, storage::write_atomic_with};

use super::{PersonalSpace, Result, Roster, State, encode, sign};

const SIGNING_DOMAIN: &str = "unbezel/workspace-relay/v1";
const SECRET_FILE_NAME: &str = "workspace-relay-secret.json";
const MAX_SECRET_FILE_BYTES: usize = 16 * 1024;
const MAX_ID_BYTES: usize = 128;
const MAX_ADDR_BYTES: usize = 256;
const MAX_NODE_NAME_BYTES: usize = 128;
const MAX_TOKEN_BYTES: usize = 4096;
const MAX_SIGNATURE_BYTES: usize = 512;

/// Signed body of a workspace-wide relay configuration record.
///
/// Contains NO plaintext credentials (`token_blake3` is a 64-hex BLAKE3 digest).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRelayBody {
    pub space: String,
    pub writer: String,
    pub writer_admission: String,
    pub counter: u64,
    pub enabled: bool,
    pub mode: String,
    pub control_addr: String,
    pub tls_sha256_pin: String,
    pub node_name: String,
    pub enable_p2p: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_blake3: Option<String>,
}

/// Ed25519-signed workspace relay record replicated across `PersonalSpace` members.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRelayRecord {
    pub body: WorkspaceRelayBody,
    pub signature: String,
}

/// Input parameters for authoring or seeding a workspace-wide relay configuration.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRelayInput {
    pub enabled: bool,
    pub mode: String,
    pub control_addr: String,
    pub tls_sha256_pin: String,
    pub node_name: String,
    pub enable_p2p: bool,
    pub bearer_token: Option<String>,
    pub clear_token: bool,
}

impl Default for WorkspaceRelayInput {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "custom".to_owned(),
            control_addr: String::new(),
            tls_sha256_pin: String::new(),
            node_name: String::new(),
            enable_p2p: true,
            bearer_token: None,
            clear_token: false,
        }
    }
}

impl fmt::Debug for WorkspaceRelayInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token_dbg = self.bearer_token.as_deref().map(|s| {
            if s.trim().is_empty() {
                "<empty>"
            } else {
                "[REDACTED]"
            }
        });
        f.debug_struct("WorkspaceRelayInput")
            .field("enabled", &self.enabled)
            .field("mode", &self.mode)
            .field("control_addr", &self.control_addr)
            .field("tls_sha256_pin", &self.tls_sha256_pin)
            .field("node_name", &self.node_name)
            .field("enable_p2p", &self.enable_p2p)
            .field("bearer_token", &token_dbg)
            .field("clear_token", &self.clear_token)
            .finish()
    }
}

/// Read-only projection of the active workspace relay configuration and local token availability.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRelayView {
    pub enabled: bool,
    pub mode: String,
    pub control_addr: String,
    pub tls_sha256_pin: String,
    pub node_name: String,
    pub enable_p2p: bool,
    pub has_token: bool,
    pub token_blake3: Option<String>,
    pub writer: String,
    pub counter: u64,
}

/// In-memory verified relay secret held in [`State`].
///
/// Deliberately does NOT implement `Serialize` or `Deserialize` so it can never be written into
/// `Stored` (`personal-space-v1.json`).
#[derive(Clone, PartialEq, Eq)]
pub(super) struct VerifiedRelaySecret {
    pub(super) bearer_token: String,
    pub(super) token_blake3: String,
}

impl fmt::Debug for VerifiedRelaySecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedRelaySecret")
            .field("token_blake3", &self.token_blake3)
            .field("bearer_token", &"[REDACTED]")
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
struct StoredWorkspaceRelaySecret {
    bearer_token: String,
    token_blake3: String,
}

/// Computes the canonical 64-character lowercase hex BLAKE3 digest of a trimmed relay bearer token.
pub fn relay_token_blake3(token: &str) -> String {
    blake3::hash(token.trim().as_bytes()).to_hex().to_string()
}

pub(super) fn secret_file_path(roster_path: &Path) -> PathBuf {
    roster_path.with_file_name(SECRET_FILE_NAME)
}

fn signing_bytes(body: &WorkspaceRelayBody) -> Result<Vec<u8>> {
    encode(&(SIGNING_DOMAIN, body))
}

fn is_valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_ID_BYTES && !s.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn is_valid_hex_64_lower(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_tls_pin(pin: &str) -> bool {
    pin.len() == 64 && pin.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_control_addr(addr: &str) -> bool {
    if addr.is_empty()
        || addr.len() > MAX_ADDR_BYTES
        || addr
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'@' | b'/' | b'?' | b'#'))
    {
        return false;
    }
    if let Some(rest) = addr.strip_prefix('[') {
        let Some((host, port_part)) = rest.split_once("]:") else {
            return false;
        };
        if host.is_empty() || host.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        return port_part.parse::<u16>().is_ok_and(|port| port > 0);
    }
    let Some((host, port_part)) = addr.rsplit_once(':') else {
        return false;
    };
    !host.is_empty() && !host.contains(':') && port_part.parse::<u16>().is_ok_and(|port| port > 0)
}

fn is_valid_bearer_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_TOKEN_BYTES
        && !token.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

impl WorkspaceRelayBody {
    fn validate_fields(&self) -> Result<()> {
        if !is_valid_id(&self.space)
            || !is_valid_id(&self.writer)
            || !is_valid_id(&self.writer_admission)
        {
            return Err("工作空间中继标识字段无效".into());
        }
        if self.counter == 0 || self.counter == u64::MAX {
            return Err("工作空间中继版本计数无效".into());
        }
        if self.mode != "custom" && self.mode != "official" {
            return Err("无效的工作空间中继模式".into());
        }
        if self.control_addr.len() > MAX_ADDR_BYTES
            || self.control_addr.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err("工作空间中继地址格式无效".into());
        }
        if self.tls_sha256_pin.len() > 64
            || self.tls_sha256_pin.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err("工作空间中继证书指纹格式无效".into());
        }
        if self.node_name.len() > MAX_NODE_NAME_BYTES
            || self.node_name.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err("工作空间中继节点名称超出长度限制或包含控制字符".into());
        }
        if let Some(ref digest) = self.token_blake3
            && !is_valid_hex_64_lower(digest)
        {
            return Err("工作空间中继凭据摘要格式无效".into());
        }
        if self.enabled && self.mode == "custom" {
            if !is_valid_control_addr(&self.control_addr) {
                return Err("启用自建中继时必须提供有效的中继控制地址（host:port）".into());
            }
            if !is_valid_tls_pin(&self.tls_sha256_pin) {
                return Err("启用自建中继时必须提供 64 位十六进制 TLS 证书指纹".into());
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn matches_config(
        &self,
        enabled: bool,
        mode: &str,
        control_addr: &str,
        tls_sha256_pin: &str,
        node_name: &str,
        enable_p2p: bool,
        token_blake3: Option<&str>,
    ) -> bool {
        self.enabled == enabled
            && self.mode == mode
            && self.control_addr == control_addr
            && self.tls_sha256_pin == tls_sha256_pin
            && self.node_name == node_name
            && self.enable_p2p == enable_p2p
            && self.token_blake3.as_deref() == token_blake3
    }
}

impl WorkspaceRelayRecord {
    pub(super) fn current(&self, roster: &Roster) -> bool {
        let b = &self.body;
        roster.space.as_ref() == Some(&b.space)
            && roster
                .members
                .get(&b.writer)
                .is_some_and(|m| m.admission == b.writer_admission)
    }

    #[allow(clippy::type_complexity)]
    fn ordering_key(
        &self,
    ) -> (
        u64,
        &str,
        bool,
        &str,
        &str,
        &str,
        &str,
        bool,
        Option<&str>,
        &str,
    ) {
        let b = &self.body;
        (
            b.counter,
            b.writer.as_str(),
            b.enabled,
            b.mode.as_str(),
            b.control_addr.as_str(),
            b.tls_sha256_pin.as_str(),
            b.node_name.as_str(),
            b.enable_p2p,
            b.token_blake3.as_deref(),
            self.signature.as_str(),
        )
    }
}

pub(super) fn validate_record(roster: &Roster, record: &WorkspaceRelayRecord) -> Result<()> {
    let b = &record.body;
    if roster.space.as_ref() != Some(&b.space) {
        return Err("工作空间中继记录与当前个人空间不匹配".into());
    }
    let member = roster
        .members
        .get(&b.writer)
        .filter(|m| m.admission == b.writer_admission)
        .ok_or_else(|| "工作空间中继签名成员不在有效名册中".to_owned())?;
    b.validate_fields()?;
    if record.signature.is_empty() || record.signature.len() > MAX_SIGNATURE_BYTES {
        return Err("工作空间中继签名格式无效".into());
    }
    member.device.verify(&signing_bytes(b)?, &record.signature)
}

/// Validates `incoming` against `roster` and deterministically merges it into `slot` using
/// Lamport `(body.counter, &body.writer)` ordering.
pub(super) fn validate_and_merge(
    slot: &mut Option<WorkspaceRelayRecord>,
    roster: &Roster,
    incoming: WorkspaceRelayRecord,
) -> Result<bool> {
    validate_record(roster, &incoming)?;
    if slot
        .as_ref()
        .is_none_or(|old| incoming.ordering_key() > old.ordering_key())
    {
        *slot = Some(incoming);
        Ok(true)
    } else {
        Ok(false)
    }
}

pub(super) fn reconcile_relay(
    slot: &mut Option<WorkspaceRelayRecord>,
    secret: &mut Option<VerifiedRelaySecret>,
    roster: &Roster,
    owner: &str,
    identity: &NodeIdentity,
    prior_owner_admission: Option<&str>,
) -> Result<()> {
    let Some(me) = roster.members.get(owner) else {
        *slot = None;
        *secret = None;
        return Ok(());
    };
    if prior_owner_admission != Some(me.admission.as_str()) {
        // Local device was NOT continuously admitted under `me.admission` (e.g. removed while
        // offline and re-admitted under a fresh admission ID). Never carry over or re-sign any
        // pre-removal cached relay record; wait to ingest the surviving workspace's authoritative
        // record during `RelaySync`.
        *slot = None;
        *secret = None;
        return Ok(());
    }
    if let Some(existing) = slot.as_ref()
        && !existing.current(roster)
    {
        if existing.body.writer != owner
            && roster.space.as_ref() == Some(&existing.body.space)
            && let Some(counter) = existing
                .body
                .counter
                .checked_add(1)
                .filter(|&c| c < u64::MAX)
        {
            // Retain an already-verified workspace relay setting when a different member who
            // originally authored it departs, re-signing under the continuously admitted local
            // member so retired credentials never remain authoritative on disk or over gossip.
            let body = WorkspaceRelayBody {
                space: existing.body.space.clone(),
                writer: owner.to_owned(),
                writer_admission: me.admission.clone(),
                counter,
                enabled: existing.body.enabled,
                mode: existing.body.mode.clone(),
                control_addr: existing.body.control_addr.clone(),
                tls_sha256_pin: existing.body.tls_sha256_pin.clone(),
                node_name: existing.body.node_name.clone(),
                enable_p2p: existing.body.enable_p2p,
                token_blake3: existing.body.token_blake3.clone(),
            };
            body.validate_fields()?;
            let signature = sign(identity, &signing_bytes(&body)?)?;
            *slot = Some(WorkspaceRelayRecord { body, signature });
        } else {
            *slot = None;
        }
    }
    let expected_digest = slot.as_ref().and_then(|r| r.body.token_blake3.as_deref());
    if secret
        .as_ref()
        .is_some_and(|s| Some(s.token_blake3.as_str()) != expected_digest)
    {
        *secret = None;
    }
    Ok(())
}

pub(super) fn load_secret_file(path: &Path) -> Result<Option<VerifiedRelaySecret>> {
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let bytes = std::fs::read(path).map_err(|e| format!("读取工作空间中继凭据失败: {e}"))?;
    if bytes.len() > MAX_SECRET_FILE_BYTES {
        return Err("工作空间中继凭据文件过大".into());
    }
    let stored: StoredWorkspaceRelaySecret =
        serde_json::from_slice(&bytes).map_err(|_| "解析工作空间中继凭据失败".to_owned())?;
    let token = stored.bearer_token.trim();
    let digest = stored.token_blake3.trim().to_ascii_lowercase();
    if !is_valid_bearer_token(token) || !is_valid_hex_64_lower(&digest) {
        return Err("工作空间中继凭据文件字段格式无效".into());
    }
    if relay_token_blake3(token) != digest {
        return Err("工作空间中继凭据摘要校验不匹配".into());
    }
    Ok(Some(VerifiedRelaySecret {
        bearer_token: token.to_owned(),
        token_blake3: digest,
    }))
}

pub(super) fn save_secret_file(path: &Path, secret: &VerifiedRelaySecret) -> Result<()> {
    let payload = StoredWorkspaceRelaySecret {
        bearer_token: secret.bearer_token.clone(),
        token_blake3: secret.token_blake3.clone(),
    };
    let bytes =
        serde_json::to_vec_pretty(&payload).map_err(|_| "序列化工作空间中继凭据失败".to_owned())?;
    write_atomic_with(path, |out| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            out.get_ref()
                .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        out.write_all(&bytes)
    })
    .map_err(|e| format!("保存工作空间中继凭据失败: {e}"))
}

pub(super) fn remove_secret_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("清理工作空间中继凭据失败: {e}")),
    }
}

fn normalize_mode(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("custom") {
        Ok("custom".to_owned())
    } else if trimmed.eq_ignore_ascii_case("official") {
        Ok("official".to_owned())
    } else {
        Err("无效的工作空间中继模式（仅支持 custom 或 official）".into())
    }
}

fn trim_owned(raw: String) -> String {
    if raw.trim().len() == raw.len() {
        raw
    } else {
        raw.trim().to_owned()
    }
}

fn write_local_relay(
    state: &mut State,
    owner: &str,
    identity: &NodeIdentity,
    input: WorkspaceRelayInput,
    only_if_absent: bool,
) -> Result<bool> {
    let WorkspaceRelayInput {
        enabled,
        mode: raw_mode,
        control_addr: raw_addr,
        tls_sha256_pin: raw_pin,
        node_name: raw_name,
        enable_p2p,
        bearer_token,
        clear_token,
    } = input;
    if !state.active(owner) {
        return Err("尚未加入个人空间".into());
    }
    if only_if_absent && (state.workspace_relay.is_some() || state.relay_initial_sync_pending) {
        return Ok(false);
    }
    let space = state.roster.space.clone().ok_or("尚未加入个人空间")?;
    let writer_admission = state
        .roster
        .members
        .get(owner)
        .ok_or("本机已退出")?
        .admission
        .clone();

    let mode = normalize_mode(&raw_mode)?;
    let control_addr = trim_owned(raw_addr);
    let mut tls_sha256_pin = trim_owned(raw_pin);
    tls_sha256_pin.make_ascii_lowercase();
    let node_name = trim_owned(raw_name);
    let supplied_token = bearer_token.map(trim_owned).filter(|s| !s.is_empty());

    let (next_secret, token_blake3) = if let Some(tok) = supplied_token {
        if !is_valid_bearer_token(&tok) {
            return Err("账号访问凭据不能包含空白或控制字符，且长度不超过 4096 字节".into());
        }
        let digest = relay_token_blake3(&tok);
        (
            Some(VerifiedRelaySecret {
                bearer_token: tok,
                token_blake3: digest.clone(),
            }),
            Some(digest),
        )
    } else if clear_token {
        (None, None)
    } else {
        let prev_digest = state
            .workspace_relay
            .as_ref()
            .and_then(|r| r.body.token_blake3.clone());
        let prev_secret = state
            .workspace_relay_secret
            .clone()
            .filter(|s| prev_digest.as_deref() == Some(s.token_blake3.as_str()));
        (prev_secret, prev_digest)
    };

    if let Some(existing) = &state.workspace_relay
        && existing.body.space == space
        && existing.current(&state.roster)
        && existing.body.matches_config(
            enabled,
            &mode,
            &control_addr,
            &tls_sha256_pin,
            &node_name,
            enable_p2p,
            token_blake3.as_deref(),
        )
    {
        if state.workspace_relay_secret != next_secret {
            state.workspace_relay_secret = next_secret;
            return Ok(true);
        }
        return Ok(false);
    }

    let counter = state
        .workspace_relay
        .as_ref()
        .map_or(Some(1), |r| r.body.counter.checked_add(1))
        .filter(|&c| c < u64::MAX)
        .ok_or("工作空间中继版本计数已满")?;

    let body = WorkspaceRelayBody {
        space,
        writer: owner.to_owned(),
        writer_admission,
        counter,
        enabled,
        mode,
        control_addr,
        tls_sha256_pin,
        node_name,
        enable_p2p,
        token_blake3,
    };
    body.validate_fields()?;
    let signature = sign(identity, &signing_bytes(&body)?)?;
    state.workspace_relay = Some(WorkspaceRelayRecord { body, signature });
    state.workspace_relay_secret = next_secret;
    state.relay_initial_sync_pending = false;
    Ok(true)
}

impl State {
    pub(super) fn matched_relay_token(&self) -> Option<String> {
        let expected = self
            .workspace_relay
            .as_ref()?
            .body
            .token_blake3
            .as_deref()?;
        let sec = self.workspace_relay_secret.as_ref()?;
        (sec.token_blake3 == expected).then(|| sec.bearer_token.clone())
    }

    pub(super) fn apply_workspace_relay(
        &mut self,
        incoming_record: Option<WorkspaceRelayRecord>,
        incoming_token: Option<String>,
    ) -> Result<()> {
        let verified_secret = match incoming_token {
            Some(raw) => {
                let trimmed = raw.trim();
                if !is_valid_bearer_token(trimmed) {
                    return Err("工作空间中继凭据格式无效".into());
                }
                let digest = relay_token_blake3(trimmed);
                Some(VerifiedRelaySecret {
                    bearer_token: trimmed.to_owned(),
                    token_blake3: digest,
                })
            }
            None => None,
        };

        match (incoming_record, verified_secret) {
            (None, None) => Ok(()),
            (Some(rec), Some(sec)) => {
                validate_record(&self.roster, &rec)?;
                if rec.body.token_blake3.as_deref() != Some(sec.token_blake3.as_str()) {
                    return Err("工作空间中继凭据与签名摘要不匹配".into());
                }
                let won = validate_and_merge(&mut self.workspace_relay, &self.roster, rec)?;
                let matches_current = self
                    .workspace_relay
                    .as_ref()
                    .and_then(|r| r.body.token_blake3.as_deref())
                    == Some(sec.token_blake3.as_str());
                if won || matches_current {
                    self.workspace_relay_secret = Some(sec);
                }
                self.relay_initial_sync_pending = false;
                Ok(())
            }
            (Some(rec), None) => {
                validate_and_merge(&mut self.workspace_relay, &self.roster, rec)?;
                self.relay_initial_sync_pending = false;
                Ok(())
            }
            (None, Some(sec)) => {
                let matches_current = self
                    .workspace_relay
                    .as_ref()
                    .and_then(|r| r.body.token_blake3.as_deref())
                    == Some(sec.token_blake3.as_str());
                if !matches_current {
                    return Err("工作空间中继凭据与当前签名摘要不匹配".into());
                }
                self.workspace_relay_secret = Some(sec);
                Ok(())
            }
        }
    }
}

impl PersonalSpace {
    /// Monotonic counter tracking workspace relay configuration or secret changes.
    pub fn relay_revision(&self) -> u64 {
        self.state.borrow().relay_revision
    }

    /// Returns the active signed workspace relay configuration view, if joined and configured.
    pub fn workspace_relay(&self) -> Option<WorkspaceRelayView> {
        let s = self.state.borrow();
        if !s.active(&self.owner) {
            return None;
        }
        let rec = s.workspace_relay.as_ref()?;
        let b = &rec.body;
        Some(WorkspaceRelayView {
            enabled: b.enabled,
            mode: b.mode.clone(),
            control_addr: b.control_addr.clone(),
            tls_sha256_pin: b.tls_sha256_pin.clone(),
            node_name: b.node_name.clone(),
            enable_p2p: b.enable_p2p,
            has_token: s.matched_relay_token().is_some(),
            token_blake3: b.token_blake3.clone(),
            writer: b.writer.clone(),
            counter: b.counter,
        })
    }

    /// Returns the verified plaintext bearer token matching the active `WorkspaceRelayRecord`'s
    /// `token_blake3`, or `None` if unjoined, unconfigured, or awaiting secret gossip.
    pub fn workspace_relay_secret(&self) -> Option<String> {
        let s = self.state.borrow();
        if !s.active(&self.owner) {
            return None;
        }
        s.matched_relay_token()
    }

    /// Builds a ready-to-connect [`RelayControlEndpoint`] when the workspace has an enabled,
    /// valid custom relay profile and this member holds the matching verified bearer token.
    pub fn workspace_relay_endpoint(&self) -> Option<RelayControlEndpoint> {
        let s = self.state.borrow();
        if !s.active(&self.owner) {
            return None;
        }
        let rec = s.workspace_relay.as_ref()?;
        let b = &rec.body;
        if !b.enabled
            || b.mode != "custom"
            || !is_valid_control_addr(&b.control_addr)
            || !is_valid_tls_pin(&b.tls_sha256_pin)
        {
            return None;
        }
        let bearer_token = s.matched_relay_token()?;
        Some(RelayControlEndpoint {
            control_addr: b.control_addr.clone(),
            bearer_token,
            tls_sha256_pin: b.tls_sha256_pin.to_ascii_lowercase(),
        })
    }

    /// Signs, persists, and gossips an updated workspace-wide relay configuration (storing any
    /// supplied `bearer_token` exclusively in the `0600` sibling secret file).
    pub fn set_workspace_relay(&self, input: WorkspaceRelayInput) -> Result<()> {
        self.commit(|state| {
            let _ = write_local_relay(state, &self.owner, &self.identity, input, false)?;
            Ok(())
        })
    }

    /// Atomically seeds an initial `counter = 1` workspace relay configuration right after first
    /// `Pair` if and only if the space does not yet have a `WorkspaceRelayRecord`.
    pub fn seed_workspace_relay_if_absent(&self, input: WorkspaceRelayInput) -> Result<bool> {
        let mut seeded = false;
        self.commit(|state| {
            seeded = write_local_relay(state, &self.owner, &self.identity, input, true)?;
            Ok(())
        })?;
        Ok(seeded)
    }
}
