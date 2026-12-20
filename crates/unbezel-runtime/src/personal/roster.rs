//! An append-only history of countersigned admissions and signed removals.
//! Parents are the tips visible at signing time, independent of wall clocks.
//! All certificates here are public. Neither a snapshot nor a signature from
//! the forwarding peer is authority for a change to somebody else's identity.

use super::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use unbezel_proto::{DeviceInfo, Platform};
use unbezel_transport::{NodeIdentity, PeerFingerprint, identity::verify_membership};

pub(super) type Ids = BTreeSet<String>;
pub(super) type Records = BTreeMap<String, Record>;
pub(super) type Members = BTreeMap<String, Member>;
const MAX_RECORDS: usize = 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Device {
    pub name: String,
    pub platform: Platform,
    cert: String,
}

impl Device {
    pub(super) fn local(identity: &NodeIdentity, info: &DeviceInfo) -> Self {
        Self {
            name: info.id.to_string(),
            platform: info.platform,
            cert: B64.encode(&identity.cert_chain()[0]),
        }
    }

    fn certificate(&self) -> Result<Vec<u8>> {
        if self.name.trim().is_empty() || self.name.len() > 256 || self.cert.len() > 8192 {
            return Err("无效的成员信息".into());
        }
        B64.decode(&self.cert).map_err(|_| "成员证书无效".into())
    }

    pub(super) fn fingerprint(&self) -> Result<String> {
        Ok(PeerFingerprint::from_cert_der(&self.certificate()?).full_hex())
    }

    pub(super) fn verify(&self, bytes: &[u8], signature: &str) -> Result<()> {
        let sig = B64.decode(signature).map_err(|_| "成员签名格式无效")?;
        verify_membership(&self.certificate()?, bytes, &sig).map_err(|e| e.to_string())
    }
}

pub(super) fn sign(identity: &NodeIdentity, bytes: &[u8]) -> Result<String> {
    identity
        .sign_membership(bytes)
        .map(|s| B64.encode(s))
        .map_err(|e| e.to_string())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Action {
    Join {
        // Only present for the first pair. Both peers sign the same record.
        first: Option<Device>,
        device: Device,
        nonce: [u8; 16],
    },
    Remove {
        target: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Change {
    parents: Ids,
    author: String,
    action: Action,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Record {
    change: Change,
    signature: String,
    acceptance: Option<String>,
}

impl Record {
    fn new(identity: &NodeIdentity, parents: Ids, action: Action) -> Result<Self> {
        let change = Change {
            parents,
            author: identity.fingerprint().full_hex(),
            action,
        };
        let signature = sign(identity, &encode(&change)?)?;
        Ok(Self {
            change,
            signature,
            acceptance: None,
        })
    }

    pub(super) fn id(&self) -> Result<String> {
        Ok(blake3::hash(&encode(&self.change)?).to_hex().to_string())
    }

    pub(super) fn removed(&self) -> Option<&str> {
        match &self.change.action {
            Action::Remove { target } => Some(target),
            Action::Join { .. } => None,
        }
    }
}

pub(super) fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|e| e.to_string())
}

#[derive(Clone, Debug)]
pub(super) struct Member {
    pub device: Device,
    pub admission: String,
}

#[derive(Clone, Default, Debug)]
pub(super) struct Roster {
    pub records: Records,
    pub space: Option<String>,
    pub members: Members,
    pub identities: Ids,
    // Rebuilt from verified records only, never loaded as authority from disk.
    order: Vec<String>,
    ancestors: BTreeMap<String, Ids>,
    tips: Ids,
}

impl Roster {
    pub(super) fn proposal(
        &self,
        identity: &NodeIdentity,
        local: Device,
        remote: Device,
    ) -> Result<Record> {
        let mut nonce = [0; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "无法生成加入标识")?;
        let action = Action::Join {
            first: self.space.is_none().then_some(local),
            device: remote,
            nonce,
        };
        let record = Record::new(identity, self.tips.clone(), action)?;
        self.validate(&record, false)?;
        Ok(record)
    }

    pub(super) fn accept(
        &self,
        mut proposal: Record,
        identity: &NodeIdentity,
        local: &Device,
        peer: &str,
    ) -> Result<Record> {
        if proposal.change.author != peer
            || proposal.change.parents != self.tips
            || !matches!(&proposal.change.action, Action::Join {device, ..} if device == local)
        {
            return Err("加入请求与已核对的双方身份或名册不一致".into());
        }
        self.validate(&proposal, false)?;
        proposal.acceptance = Some(sign(identity, &encode(&proposal.change)?)?);
        Ok(proposal)
    }

    pub(super) fn remove(&mut self, identity: &NodeIdentity, target: &str) -> Result<()> {
        let record = Record::new(
            identity,
            self.tips.clone(),
            Action::Remove {
                target: target.to_owned(),
            },
        )?;
        self.merge([(record.id()?, record)].into())
    }

    fn past(&self, parents: &Ids) -> Result<Ids> {
        let mut past = parents.clone();
        for id in parents {
            past.extend(
                self.ancestors
                    .get(id)
                    .ok_or("缺少先前的成员记录")?
                    .iter()
                    .cloned(),
            );
        }
        Ok(past)
    }

    /// Compute authorisation at the time of a change, then separately project the
    /// merged frontier. A concurrent ban of an introducer suspends its new branch,
    /// while introductions the remover had already seen survive.
    fn project(&self, known: &Ids) -> Result<Members> {
        let mut bans: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
        for id in known {
            if let Some(target) = self.records[id].removed() {
                bans.entry(target).or_default().push(id);
            }
        }
        let mut members = Members::new();
        let mut suspended = Ids::new();
        for id in self.order.iter().filter(|id| known.contains(*id)) {
            let change = &self.records[id].change;
            let Action::Join { first, device, .. } = &change.action else {
                continue;
            };
            let past = &self.ancestors[id];
            let can_add = |fp: &str| {
                bans.get(fp)
                    .is_none_or(|rev| rev.iter().all(|r| past.contains(*r)))
            };
            if let Some(first) = first
                && can_add(&change.author)
            {
                members.insert(
                    change.author.clone(),
                    Member {
                        device: first.clone(),
                        admission: id.clone(),
                    },
                );
            }
            let fp = device.fingerprint()?;
            if first.is_none()
                && (suspended.contains(&change.author)
                    || bans.get(change.author.as_str()).is_some_and(|rev| {
                        rev.iter()
                            .any(|r| !past.contains(*r) && !self.ancestors[*r].contains(id))
                    }))
            {
                if !members.contains_key(&fp) {
                    suspended.insert(fp);
                }
                continue;
            }
            if can_add(&fp) {
                suspended.remove(&fp);
                members.entry(fp).or_insert_with(|| Member {
                    device: device.clone(),
                    admission: id.clone(),
                });
            }
        }
        Ok(members)
    }

    fn validate(&self, record: &Record, complete: bool) -> Result<Ids> {
        let change = &record.change;
        let past = self.past(&change.parents)?;
        let prior = self.project(&past)?;
        let bytes = encode(change)?;
        let actor = match &change.action {
            Action::Join {
                first: Some(first), ..
            } if self.records.is_empty() && first.fingerprint()? == change.author => first,
            Action::Join { first: Some(_), .. } => return Err("不能合并不同的个人空间".into()),
            _ => {
                &prior
                    .get(&change.author)
                    .ok_or("签名者不在该版本的名册中")?
                    .device
            }
        };
        actor.verify(&bytes, &record.signature)?;
        match &change.action {
            Action::Join { device, .. } => {
                let fp = device.fingerprint()?;
                if fp == change.author || prior.contains_key(&fp) {
                    return Err("设备已在个人空间中".into());
                }
                if complete {
                    device.verify(
                        &bytes,
                        record.acceptance.as_deref().ok_or("缺少新设备确认")?,
                    )?;
                } else if record.acceptance.is_some() {
                    return Err("已使用的加入请求".into());
                }
            }
            Action::Remove { target }
                if !prior.contains_key(target) || record.acceptance.is_some() =>
            {
                return Err("移除目标不在该版本的名册中".into());
            }
            Action::Remove { .. } => {}
        }
        Ok(past)
    }

    /// Work on a copy. A missing parent or an invalid record rejects the entire delta.
    pub(super) fn merge(&mut self, mut delta: Records) -> Result<()> {
        delta.retain(|id, _| !self.records.contains_key(id));
        if delta.is_empty() {
            return Ok(());
        }
        if self.records.len() + delta.len() > MAX_RECORDS {
            return Err("名册记录过多".into());
        }
        let mut next = self.clone();
        while !delta.is_empty() {
            let id = delta
                .iter()
                .find(|(_, r)| {
                    r.change
                        .parents
                        .iter()
                        .all(|p| next.records.contains_key(p))
                })
                .map(|(id, _)| id.clone())
                .ok_or("名册变更缺少依赖")?;
            let record = delta.remove(&id).expect("selected delta");
            if record.id()? != id {
                return Err("无效的成员记录标识".into());
            }
            let past = next.validate(&record, true)?;
            next.identities.insert(record.change.author.clone());
            if let Action::Join { device, .. } = &record.change.action {
                next.identities.insert(device.fingerprint()?);
            }
            next.space.get_or_insert_with(|| id.clone());
            next.ancestors.insert(id.clone(), past);
            next.tips.retain(|p| !record.change.parents.contains(p));
            next.tips.insert(id.clone());
            next.order.push(id.clone());
            next.records.insert(id, record);
        }
        next.order.sort_by(|a, b| {
            next.ancestors[a]
                .len()
                .cmp(&next.ancestors[b].len())
                .then_with(|| a.cmp(b))
        });
        next.members = next.project(&next.records.keys().cloned().collect())?;
        *self = next;
        Ok(())
    }
}
