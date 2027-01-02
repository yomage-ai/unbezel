//! Personal membership survives disconnection. A member's name, LAN address
//! and pairing code are never an authentication decision.
pub(crate) mod layout;
mod link;
pub mod relay;
mod roster;
pub mod table;
pub mod updates;

pub use layout::default_display_for_platform;
pub use relay::{
    WorkspaceRelayBody, WorkspaceRelayInput, WorkspaceRelayRecord, WorkspaceRelayView,
    relay_token_blake3,
};

use roster::{Ids, Records, Roster, encode, sign};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::watch;
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_proto::Platform;
use unbezel_transport::{NodeIdentity, PeerFingerprint, storage::write_atomic};

type Result<T> = std::result::Result<T, String>;
type Receipts = BTreeMap<String, BTreeMap<String, Receipt>>;

#[derive(Debug, Clone, Copy)]
struct PeerSyncProgress {
    link_id: u64,
    acked_rev: Option<(u64, u64, u64)>,
}

type PeerPublishedMap = HashMap<String, PeerSyncProgress>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Receipt {
    admission: String,
    signature: String,
}
const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
struct State {
    roster: Roster,
    reports: updates::Reports,
    report_revision: u64,
    layout: layout::Layout,
    layout_revision: u64,
    geometries: layout::Geometries,
    geometry_revision: u64,
    workspace_relay: Option<relay::WorkspaceRelayRecord>,
    workspace_relay_secret: Option<relay::VerifiedRelaySecret>,
    relay_initial_sync_pending: bool,
    relay_revision: u64,
    paused: BTreeMap<String, String>,
    receipts: Receipts,
    failed: bool,
    revision: u64,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    version: u8,
    owner: String,
    #[serde(default)]
    reports: Vec<updates::Report>,
    #[serde(default)]
    positions: Vec<layout::Position>,
    #[serde(default)]
    layout_clock: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    geometries: Vec<layout::Geometry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_relay: Option<relay::WorkspaceRelayRecord>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    relay_initial_sync_pending: bool,
    records: Records,
    paused: BTreeMap<String, String>,
    receipts: Receipts,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersonalDevice {
    pub fingerprint: String,
    pub name: String,
    pub platform: Platform,
    pub paused: bool,
}

/// Immutable read snapshots; all persistent mutations are serialised, including
/// competing inbound/outbound connections. No disk I/O on the input event loop.
#[derive(Clone)]
pub struct PersonalSpace {
    owner: String,
    identity: Arc<NodeIdentity>,
    path: PathBuf,
    writer: Arc<OrderedMutex<()>>,
    state: watch::Sender<Arc<State>>,
    next_link_id: Arc<AtomicU64>,
    /// Tracks `(link_id, (roster_rev, layout_rev, geometry_rev))` confirmed sent over each live
    /// peer's active `follow` stream so WAN metadata sync never marks unconfirmed edits as synced.
    peer_published_revs: Arc<OrderedMutex<PeerPublishedMap>>,
}

impl std::fmt::Debug for PersonalSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersonalSpace")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl State {
    fn active(&self, fp: &str) -> bool {
        !self.failed && self.roster.members.contains_key(fp)
    }

    fn allows(&self, fp: &str) -> bool {
        self.active(fp) && !self.paused.contains_key(fp)
    }

    fn apply_receipts(&mut self, receipts: Receipts) -> Result<()> {
        for (id, signatures) in receipts {
            if self
                .roster
                .records
                .get(&id)
                .is_none_or(|r| r.removed().is_none())
            {
                return Err("未知的撤销回执".into());
            }
            for (fp, receipt) in signatures {
                let Some(member) = self.roster.members.get(&fp) else {
                    continue;
                };
                if receipt.admission != member.admission {
                    continue;
                }
                let saved = self.receipts.entry(id.clone()).or_default();
                if saved
                    .get(&fp)
                    .is_none_or(|old| old.admission != member.admission)
                {
                    member.device.verify(
                        &encode(&("receipt", &id, &member.admission))?,
                        &receipt.signature,
                    )?;
                    saved.insert(fp, receipt);
                }
            }
        }
        Ok(())
    }

    fn reconcile(
        &mut self,
        owner: &str,
        identity: &NodeIdentity,
        prior_owner_admission: Option<&str>,
    ) -> Result<()> {
        self.reconcile_reports(owner);
        self.layout.reconcile(&self.roster, owner, identity)?;
        layout::reconcile_geometries(&mut self.geometries, &self.roster, owner);
        relay::reconcile_relay(
            &mut self.workspace_relay,
            &mut self.workspace_relay_secret,
            &self.roster,
            owner,
            identity,
            prior_owner_admission,
        )?;
        if !self.roster.members.contains_key(owner) || self.workspace_relay.is_some() {
            self.relay_initial_sync_pending = false;
        }
        let members = &self.roster.members;
        self.paused
            .retain(|fp, id| members.get(fp).is_some_and(|m| m.admission == *id));
        for (id, record) in &self.roster.records {
            if record.removed().is_none() {
                continue;
            }
            let receipts = self.receipts.entry(id.clone()).or_default();
            receipts.retain(|fp, ack| {
                members
                    .get(fp)
                    .is_some_and(|m| m.admission == ack.admission)
            });
            if let Some(me) = members.get(owner)
                && !receipts.contains_key(owner)
            {
                let signature = sign(identity, &encode(&("receipt", id, &me.admission))?)?;
                receipts.insert(
                    owner.to_string(),
                    Receipt {
                        admission: me.admission.clone(),
                        signature,
                    },
                );
            }
        }
        Ok(())
    }

    fn persist(&self, path: &Path, owner: &str) -> Result<()> {
        let bytes = encode(&Stored {
            owner: owner.to_owned(),
            version: 1,
            reports: self.reports.values().cloned().collect(),
            positions: self.layout.positions.values().cloned().collect(),
            layout_clock: self.layout.clock,
            geometries: self.geometries.values().cloned().collect(),
            workspace_relay: self.workspace_relay.clone(),
            relay_initial_sync_pending: self.relay_initial_sync_pending,
            records: self.roster.records.clone(),
            paused: self.paused.clone(),
            receipts: self.receipts.clone(),
        })?;
        if bytes.len() > MAX_BYTES {
            return Err("名册超出存储上限".into());
        }
        let secret_path = relay::secret_file_path(path);
        if let Some(secret) = &self.workspace_relay_secret {
            relay::save_secret_file(&secret_path, secret)?;
        }
        write_atomic(path, &bytes).map_err(|e| format!("名册保存失败，请检查存储后重试：{e}"))?;
        if self.workspace_relay_secret.is_none() {
            relay::remove_secret_file(&secret_path)?;
        }
        Ok(())
    }
}

/// Lightweight async watcher notified whenever the `PersonalSpace` roster, layout positions,
/// display geometries, or update reports change.
pub struct PersonalSpaceWatcher {
    rx: watch::Receiver<Arc<State>>,
}

impl std::fmt::Debug for PersonalSpaceWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersonalSpaceWatcher")
            .finish_non_exhaustive()
    }
}

impl PersonalSpaceWatcher {
    /// Waits until the next state mutation in the watched [`PersonalSpace`].
    /// Returns `false` if the space has been dropped.
    pub async fn changed(&mut self) -> bool {
        self.rx.changed().await.is_ok()
    }
}

impl PersonalSpace {
    pub fn watch(&self) -> PersonalSpaceWatcher {
        PersonalSpaceWatcher {
            rx: self.state.subscribe(),
        }
    }

    pub fn open(path: PathBuf, identity: NodeIdentity) -> Result<Self> {
        let owner = identity.fingerprint().full_hex();
        let mut state = State::default();
        if path.try_exists().map_err(|e| e.to_string())? {
            let data = std::fs::read(&path).map_err(|e| e.to_string())?;
            if data.len() > MAX_BYTES {
                return Err("名册文件过大".into());
            }
            let stored: Stored = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
            if stored.version != 1 || stored.owner != owner {
                return Err("名册版本或本机身份不符，请恢复原身份".into());
            }
            state.roster.merge(stored.records)?;
            state.apply_reports(stored.reports)?;
            state.layout.clock = stored.layout_clock;
            state.apply_positions(stored.positions)?;
            state.apply_geometries(stored.geometries)?;
            state.paused = stored.paused;
            state.apply_receipts(stored.receipts)?;
            state.relay_initial_sync_pending = stored.relay_initial_sync_pending;
            if let Some(record) = stored.workspace_relay {
                state.apply_workspace_relay(Some(record), None)?;
            }
            state.workspace_relay_secret =
                relay::load_secret_file(&relay::secret_file_path(&path))?;
            let prior_owner_adm = state
                .roster
                .members
                .get(&owner)
                .map(|m| m.admission.clone());
            state.reconcile(&owner, &identity, prior_owner_adm.as_deref())?;
        }
        Ok(Self {
            owner,
            path,
            identity: Arc::new(identity),
            writer: Arc::new(OrderedMutex::new(
                (),
                LockRank::PERSONAL_SPACE_WRITER,
                "PersonalSpace::writer",
            )),
            state: watch::channel(Arc::new(state)).0,
            next_link_id: Arc::new(AtomicU64::new(0)),
            peer_published_revs: Arc::new(OrderedMutex::new(
                HashMap::new(),
                LockRank::LEAF,
                "PersonalSpace::peer_published_revs",
            )),
        })
    }

    pub fn report_revision(&self) -> u64 {
        self.state.borrow().report_revision
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub fn revision(&self) -> u64 {
        self.state.borrow().revision
    }

    pub fn is_blocked(&self) -> bool {
        self.state.borrow().failed
    }

    pub(crate) fn local_fingerprint(&self) -> PeerFingerprint {
        self.identity.fingerprint()
    }

    pub fn joined(&self) -> bool {
        self.state.borrow().active(&self.owner)
    }

    /// Returns `true` when this device newly joined or re-admitted via `pair()` and has not yet
    /// completed its initial `RelaySync` exchange (persisted across crash/restart so pre-join
    /// bootstrap relay credentials cannot overwrite an existing workspace's relay record).
    pub fn is_initial_relay_sync_pending(&self) -> bool {
        let s = self.state.borrow();
        s.active(&self.owner) && s.relay_initial_sync_pending
    }

    pub fn has_history(&self) -> bool {
        self.state.borrow().roster.space.is_some()
    }

    pub fn allows(&self, fp: &str) -> bool {
        let s = self.state.borrow();
        s.active(&self.owner) && s.allows(fp)
    }

    /// Returns the unique active admission record ID for an allowed member `fp`.
    /// Re-admitting or replacing a member always yields a distinct admission ID.
    pub fn member_admission(&self, fp: &str) -> Option<String> {
        let s = self.state.borrow();
        if !s.active(&self.owner) {
            return None;
        }
        let fp_lower = fp.trim().to_ascii_lowercase();
        if !s.allows(&fp_lower) {
            return None;
        }
        s.roster.members.get(&fp_lower).map(|m| m.admission.clone())
    }

    /// Returns the workspace revision `(roster, layout, geometry)` last confirmed acknowledged
    /// (or published to legacy peers without ACK support) on the live personal-space sync stream
    /// to `fp`. Never returns `Some` when layout synchronization was not negotiated.
    pub fn peer_published_revision(&self, fp: &str) -> Option<(u64, u64, u64)> {
        let fp_lower = fp.trim().to_ascii_lowercase();
        self.peer_published_revs
            .lock()
            .ok()
            .and_then(|map| map.get(&fp_lower).and_then(|p| p.acked_rev))
    }

    /// Allocates and immediately reserves a monotonic `link_id` for `fp` so an exiting older
    /// `follow` task can never repopulate the entry after a replacement session starts.
    pub(super) fn alloc_link_id(&self, fp: &str) -> u64 {
        let id = self.next_link_id.fetch_add(1, Ordering::Relaxed) + 1;
        let fp_lower = fp.trim().to_ascii_lowercase();
        if let Ok(mut map) = self.peer_published_revs.lock()
            && map.get(&fp_lower).is_none_or(|old| old.link_id < id)
        {
            map.insert(
                fp_lower,
                PeerSyncProgress {
                    link_id: id,
                    acked_rev: None,
                },
            );
        }
        id
    }

    pub(super) fn record_peer_published(&self, fp: &str, link_id: u64, rev: (u64, u64, u64)) {
        let fp_lower = fp.trim().to_ascii_lowercase();
        if let Ok(mut map) = self.peer_published_revs.lock()
            && let Some(entry) = map.get_mut(&fp_lower)
            && entry.link_id == link_id
        {
            entry.acked_rev = Some(rev);
        }
    }

    pub(super) fn clear_peer_published_if(&self, fp: &str, link_id: u64) {
        let fp_lower = fp.trim().to_ascii_lowercase();
        if let Ok(mut map) = self.peer_published_revs.lock()
            && map.get(&fp_lower).is_some_and(|cur| cur.link_id == link_id)
        {
            map.remove(&fp_lower);
        }
    }

    /// Exclude personal identities from table invitations. A short code
    /// cannot authorize a session.
    pub fn has_code(&self, code: &str) -> bool {
        self.state.borrow().roster.identities.iter().any(|fp| {
            PeerFingerprint::from_hex(fp)
                .is_some_and(|id| id.short_code().eq_ignore_ascii_case(code))
        })
    }

    pub fn has_seen(&self, fp: &str) -> bool {
        let s = self.state.borrow();
        s.roster.identities.contains(fp)
    }

    pub fn devices(&self) -> Vec<PersonalDevice> {
        let s = self.state.borrow();
        if !s.active(&self.owner) {
            return Vec::new();
        }
        s.roster
            .members
            .iter()
            .filter(|(fp, _)| **fp != self.owner)
            .map(|(fp, m)| PersonalDevice {
                fingerprint: fp.clone(),
                name: m.device.name.clone(),
                platform: m.device.platform,
                paused: s.paused.contains_key(fp),
            })
            .collect()
    }

    pub fn pending_receipts(&self) -> Ids {
        let state = self.state.borrow();
        state
            .roster
            .members
            .keys()
            .filter(|fp| {
                **fp != self.owner && state.receipts.values().any(|acks| !acks.contains_key(*fp))
            })
            .cloned()
            .collect()
    }

    /// Discovery hint only. The peer must prove its full identity before use.
    pub fn reconnect_candidate(&self, code: &str) -> Option<String> {
        let s = self.state.borrow();
        if s.failed {
            return None;
        }
        let mut matches = s.roster.members.keys().filter(|fp| {
            **fp != self.owner
                && s.allows(fp)
                && PeerFingerprint::from_hex(fp)
                    .is_some_and(|p| p.short_code().eq_ignore_ascii_case(code))
        });
        let fp = matches.next()?.clone();
        matches.next().is_none().then_some(fp)
    }

    pub fn set_paused(&self, fp: &str, paused: bool) -> Result<()> {
        self.commit(|s| {
            let member = s.roster.members.get(fp).ok_or("设备已移除")?;
            if fp == self.owner || !s.active(&self.owner) {
                return Err("不可暂停本机或已退出的空间".into());
            }
            if paused {
                s.paused.insert(fp.to_owned(), member.admission.clone());
            } else {
                s.paused.remove(fp);
            }
            Ok(())
        })
    }

    pub fn remove(&self, fp: &str) -> Result<()> {
        self.commit(|s| s.roster.remove(&self.identity, fp))
    }

    pub fn leave(&self) -> Result<()> {
        self.remove(&self.owner)
    }

    pub fn retry_save(&self) -> Result<()> {
        let _lock = self.writer.lock().map_err(|_| "名册不可用")?;
        let current = self.state.borrow().clone();
        if current.failed {
            current.persist(&self.path, &self.owner)?;
            let mut saved = (*current).clone();
            saved.failed = false;
            saved.revision += 1;
            saved.layout_revision += 1;
            saved.geometry_revision += 1;
            saved.relay_revision += 1;
            self.state.send_replace(Arc::new(saved));
        }
        Ok(())
    }

    fn commit(&self, change: impl FnOnce(&mut State) -> Result<()>) -> Result<()> {
        let _lock = self.writer.lock().map_err(|_| "名册不可用")?;
        let current = self.state.borrow().clone();
        if current.failed {
            return Err("名册尚未保存，请重试".into());
        }
        let prior_owner_adm = current
            .roster
            .members
            .get(&self.owner)
            .filter(|_| current.active(&self.owner))
            .map(|m| m.admission.clone());
        let mut next = (*current).clone();
        change(&mut next)?;
        next.reconcile(&self.owner, &self.identity, prior_owner_adm.as_deref())?;
        let roster_changed = next.roster.records.len() != current.roster.records.len()
            || next.paused != current.paused
            || next.receipts != current.receipts
            || next.roster.space != current.roster.space;
        let moved = next.layout != current.layout;
        let geometry_changed = next.geometries != current.geometries;
        let reported = next.reports != current.reports;
        let relay_changed = next.workspace_relay != current.workspace_relay
            || next.workspace_relay_secret != current.workspace_relay_secret
            || next.relay_initial_sync_pending != current.relay_initial_sync_pending;
        if !roster_changed && !moved && !geometry_changed && !reported && !relay_changed {
            return Ok(());
        }
        next.layout_revision =
            current.layout_revision + u64::from(moved || relay_changed || roster_changed);
        next.geometry_revision =
            current.geometry_revision + u64::from(geometry_changed || roster_changed);
        next.relay_revision = current.relay_revision + u64::from(relay_changed || roster_changed);
        next.revision = current.revision + u64::from(roster_changed);
        next.report_revision = current.report_revision + u64::from(reported);
        if let Err(e) = next.persist(&self.path, &self.owner) {
            // A rejected screen move leaves the last durable position intact.
            if !roster_changed {
                return Err(e);
            }
            let mut closed = next;
            closed.failed = true;
            self.state.send_replace(Arc::new(closed));
            return Err(e);
        }
        next.failed = false;
        self.state.send_replace(Arc::new(next));
        Ok(())
    }
}

#[cfg(test)]
mod tests;
