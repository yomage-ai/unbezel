//! Each signed grant names one device, one table and a parent grant.
//! Forwarders cannot rewrite an author or turn a guest into a table owner.
use super::{Device, Result, encode, sign};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use unbezel_transport::{NodeIdentity, PeerFingerprint};

pub(super) type Records = BTreeMap<String, Signed>;
pub(super) const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Card {
    pub name: String,
    pub text: String,
    pub size: u64,
    pub hash: Option<String>,
    pub preview: Option<String>,
    pub time: u64,
    pub nonce: [u8; 16],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<(String, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<u32>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum Change {
    Create {
        name: String,
        expires: Option<u64>,
        nonce: [u8; 16],
    },
    Invite {
        fp: String,
        label: String,
        nonce: [u8; 16],
    },
    Extend {
        fp: String,
    },
    Leave {
        party: String,
    },
    Block {
        fp: String,
        // Grants made before a device left survive, including grants made
        // by the first device. A stale replica cannot extend them later.
        retained: BTreeSet<String>,
    },
    Post(Card),
    Recall {
        key: String,
    },
    Layout {
        key: String,
        revision: u64,
        position: [f32; 2],
    },
}

#[derive(Clone, Serialize, Deserialize)]
struct Body {
    circle: String,
    parent: String,
    author: Device,
    change: Change,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Signed {
    body: Body,
    signature: String,
}

pub(super) fn nonce() -> Result<[u8; 16]> {
    let mut bytes = [0; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

pub(super) fn now() -> u64 {
    std::time::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis() as u64
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(super) fn valid_name(name: &str) -> bool {
    !matches!(name.trim(), "" | "." | "..")
        && name.len() <= 240
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
}

fn signing_bytes(body: &Body) -> Result<Vec<u8>> {
    encode(&("unbezel/table/v1", body))
}

impl Signed {
    pub(super) fn issue(
        author: &Device,
        identity: &NodeIdentity,
        circle: &str,
        parent: &str,
        change: Change,
    ) -> Result<(String, Self)> {
        let body = Body {
            circle: circle.into(),
            parent: parent.into(),
            author: author.clone(),
            change,
        };
        let signature = sign(identity, &signing_bytes(&body)?)?;
        let record = Self { body, signature };
        Ok((record.id()?, record))
    }

    fn id(&self) -> Result<String> {
        Ok(blake3::hash(&encode(self)?).to_hex().to_string())
    }

    pub(super) fn content(&self) -> bool {
        matches!(self.body.change, Change::Post(_) | Change::Layout { .. })
    }

    fn verify(&self, id: &str, circle: &str) -> Result<()> {
        let b = &self.body;
        if self.id()? != id
            || if id == circle {
                !b.circle.is_empty()
                    || !b.parent.is_empty()
                    || !matches!(b.change, Change::Create { .. })
            } else {
                b.circle != circle
                    || !valid_id(&b.parent)
                    || matches!(b.change, Change::Create { .. })
            }
        {
            return Err("茶几记录不匹配".into());
        }
        b.author.verify(&signing_bytes(b)?, &self.signature)?;
        let label =
            |s: &str| !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control);
        let valid = match &b.change {
            Change::Create { name, .. } => label(name),
            Change::Invite {
                fp, label: name, ..
            } => label(name) && PeerFingerprint::from_hex(fp).is_some() && valid_id(fp),
            Change::Extend { fp } => valid_id(fp),
            Change::Block { fp, retained } => {
                valid_id(fp) && retained.iter().all(|id| valid_id(id))
            }
            Change::Leave { party } => valid_id(party),
            Change::Post(c) => {
                valid_name(&c.name)
                    && c.note.as_ref().is_none_or(|n| n.len() <= 4096)
                    && super::files::valid_manifest(c)
                    && match &c.hash {
                        None => {
                            !c.text.trim().is_empty()
                                && c.text.len() <= 65536
                                && c.preview.is_none()
                                && c.size == 0
                        }
                        Some(h) => {
                            valid_id(h)
                                && c.text.is_empty()
                                && i64::try_from(c.size).is_ok()
                                && c.preview.as_deref().is_none_or(super::files::valid_preview)
                        }
                    }
            }
            Change::Recall { key } => valid_id(key),
            Change::Layout { key, position, .. } => {
                valid_id(key) && position.iter().all(|v| v.is_finite() && v.abs() < 1e6)
            }
        };
        if !valid {
            return Err("无效的茶几内容".into());
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Grant {
    pub fp: String,
    pub party: String,
}

impl Grant {
    fn new(fp: &str, party: &str) -> Self {
        Self {
            fp: fp.into(),
            party: party.into(),
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Board {
    pub personal: bool,
    pub records: Records,
    pub name: String,
    pub expires: Option<u64>,
    pub parties: BTreeMap<String, String>,
    pub grants: BTreeMap<String, Grant>,
    pub active: BTreeMap<String, String>,
    pub cards: BTreeMap<String, (String, Device, Card)>,
    pub layout: BTreeMap<String, (u64, String, [f32; 2])>,
}

impl Board {
    // A post reserves its first free slot. Concurrent posts may claim the same
    // one. Keep the other reservations intact and break ties by signed ID.
    pub(super) fn slots(&self) -> BTreeMap<&str, u32> {
        let mut taken = BTreeSet::new();
        let mut slots = BTreeMap::new();
        for (key, (_, _, card)) in &self.cards {
            if let Some(slot) = card.slot.filter(|s| *s < 4096 && taken.insert(*s)) {
                slots.insert(key.as_str(), slot);
            }
        }
        let mut free = (0..).filter(|n| !taken.contains(n));
        for key in self.cards.keys() {
            slots.entry(key).or_insert_with(|| free.next().unwrap());
        }
        slots
    }

    pub(super) fn next_revision(&self) -> u64 {
        self.layout
            .values()
            .map(|v| v.0)
            .max()
            .unwrap_or_default()
            .saturating_add(1)
    }
    pub(super) fn live(&self, fp: &str) -> bool {
        self.active.contains_key(fp) && self.expires.is_none_or(|t| now() < t)
    }

    pub(super) fn party(&self, fp: &str) -> Option<&str> {
        self.grants
            .get(self.active.get(fp)?)
            .map(|g| g.party.as_str())
    }

    pub(super) fn knows(&self, fp: &str) -> bool {
        self.grants.values().any(|g| g.fp == fp)
    }

    pub(super) fn merge(&mut self, circle: &str, changes: Records, me: &str) -> Result<bool> {
        let mut added = false;
        for (id, record) in changes {
            if self.records.contains_key(&id) {
                continue;
            }
            record.verify(&id, circle)?;
            self.records.insert(id, record);
            added = true;
        }
        if !added {
            return Ok(false);
        }
        self.rebuild(circle, me)?;
        if self.records.len() > 4096 || encode(&self.records)?.len() > MAX_BYTES - 1024 {
            return Err("茶几目录已满".into());
        }
        Ok(true)
    }

    // An ex-member may need a removal after a long offline period. Include
    // only the removal and its grant chain, never later members or posts.
    pub(super) fn revocations(&self, me: &str, peer: &str) -> Records {
        let mut result = Records::new();
        for (id, r) in &self.records {
            let relevant = match &r.body.change {
                Change::Leave { party } => {
                    party == &r.body.circle
                        || self
                            .grants
                            .values()
                            .any(|g| g.party == *party && (g.fp == peer || g.fp == me))
                }
                Change::Block { fp, .. } => fp == me || fp == peer,
                _ => false,
            };
            if !relevant {
                continue;
            }
            let mut current = id;
            while let Some(record) = self.records.get(current) {
                if result.insert(current.clone(), record.clone()).is_some() {
                    break;
                }
                current = &record.body.parent;
            }
        }
        result
    }

    fn init_root(&mut self, circle: &str) -> Result<()> {
        let invalid = "无效的茶几授权";
        let root = &self.records.get(circle).ok_or(invalid)?.body;
        let Change::Create { name, expires, .. } = &root.change else {
            return Err(invalid.into());
        };
        self.name = name.clone();
        self.expires = *expires;
        self.grants.clear();
        self.parties.clear();
        self.active.clear();
        self.cards.clear();
        self.layout.clear();
        self.grants.insert(
            circle.into(),
            Grant {
                fp: root.author.fingerprint()?,
                party: circle.into(),
            },
        );
        self.parties.insert(circle.into(), root.author.name.clone());
        Ok(())
    }

    pub(super) fn block(&self, fp: &str) -> Change {
        let retained = self
            .grants
            .keys()
            .filter(|key| {
                let parent = &self.records[*key].body.parent;
                self.grants.get(parent).is_some_and(|g| g.fp == fp)
            })
            .cloned()
            .collect();
        Change::Block {
            fp: fp.into(),
            retained,
        }
    }

    fn invalid_grants(
        &self,
        order: &[&str],
        blocks: &BTreeMap<(String, String), BTreeSet<String>>,
    ) -> BTreeSet<String> {
        let mut invalid = BTreeSet::new();
        for id in order {
            let parent = &self.records[*id].body.parent;
            let issuer = &self.grants[parent];
            if invalid.contains(parent)
                || blocks
                    .get(&(issuer.party.clone(), issuer.fp.clone()))
                    .is_some_and(|retained| !retained.contains(*id))
            {
                invalid.insert((*id).to_owned());
            }
        }
        invalid
    }

    fn rebuild(&mut self, circle: &str, me: &str) -> Result<()> {
        self.init_root(circle)?;
        let invalid = "无效的茶几授权";
        let mut children: BTreeMap<&str, Vec<(&String, &Body)>> = BTreeMap::new();
        for (id, r) in &self.records {
            if id != circle {
                children
                    .entry(&r.body.parent)
                    .or_default()
                    .push((id, &r.body));
            }
        }
        let mut queue = vec![circle];
        let mut left = BTreeSet::new();
        let mut blocked: BTreeMap<_, BTreeSet<String>> = BTreeMap::new();
        let mut order = vec![];
        let mut recalls = BTreeSet::new();
        let mut content = vec![];
        while let Some(parent) = queue.pop() {
            let grant = self.grants[parent].clone();
            for (id, b) in children.remove(parent).unwrap_or_default() {
                if b.author.fingerprint()? != grant.fp {
                    return Err(invalid.into());
                }
                let party = &grant.party;
                match &b.change {
                    Change::Invite { fp, label, .. } if party == circle => {
                        self.parties.insert(id.clone(), label.clone());
                        self.grants.insert(id.clone(), Grant::new(fp, id));
                        order.push(id.as_str());
                        queue.push(id);
                    }
                    Change::Extend { fp } => {
                        self.grants.insert(id.clone(), Grant::new(fp, party));
                        order.push(id.as_str());
                        queue.push(id);
                    }
                    Change::Leave { party: target } if party == circle || party == target => {
                        left.insert(target.clone());
                    }
                    Change::Block { fp, retained } => {
                        blocked
                            .entry((party.clone(), fp.clone()))
                            .and_modify(|seen| seen.retain(|id| retained.contains(id)))
                            .or_insert_with(|| retained.clone());
                    }
                    Change::Recall { key } => {
                        recalls.insert((grant.fp.clone(), key.clone()));
                    }
                    Change::Post(_) | Change::Layout { .. } => content.push((id, b, grant.clone())),
                    _ => return Err(invalid.into()),
                }
            }
        }
        if !children.is_empty() {
            return Err(invalid.into());
        }
        let invalid = self.invalid_grants(&order, &blocked);
        self.parties
            .retain(|id, _| !left.contains(id) && !left.contains(circle) && !invalid.contains(id));
        let valid = |g: &Grant| {
            self.parties.contains_key(&g.party)
                && !blocked.contains_key(&(g.party.clone(), g.fp.clone()))
        };
        for (id, g) in &self.grants {
            if valid(g) && !invalid.contains(id) {
                self.active
                    .entry(g.fp.clone())
                    .or_insert_with(|| id.clone());
            }
        }
        // Even if the deadline passed while offline, recover the list of
        // originals so the expiry transaction can unlink them. All readers
        // check live() independently before exposing a card.
        if self.active.contains_key(me) {
            for (id, b, g) in content {
                if !valid(&g) || invalid.contains(&b.parent) {
                    continue;
                }
                match &b.change {
                    Change::Post(c) if !recalls.contains(&(g.fp.clone(), id.clone())) => {
                        self.cards
                            .insert(id.clone(), (g.fp, b.author.clone(), c.clone()));
                    }
                    Change::Layout {
                        key,
                        revision,
                        position,
                    } => {
                        let place = self.layout.entry(key.clone()).or_default();
                        if (*revision, id) > (place.0, &place.1) {
                            *place = (*revision, id.clone(), *position);
                        }
                    }
                    _ => {}
                }
            }
        }
        self.prune_content();
        Ok(())
    }

    fn prune_content(&mut self) {
        self.records.retain(|id, entry| match &entry.body.change {
            Change::Post(_) => self.cards.contains_key(id),
            Change::Layout { key, .. } => {
                self.cards.contains_key(key) && self.layout.get(key).is_some_and(|v| &v.1 == id)
            }
            _ => true,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::{DeviceCapabilities, DeviceInfo, DeviceRole, DisplaySpec, Platform};

    fn signer(name: &str) -> (NodeIdentity, Device, String) {
        let key = NodeIdentity::generate(name).unwrap();
        let info = DeviceInfo::new(
            name.into(),
            name,
            Platform::Ios,
            DeviceRole::Pocket,
            DisplaySpec::from_diagonal_inches(1080, 1920, 7., 1.),
            DeviceCapabilities::mobile_pocket(),
        );
        let device = Device::local(&key, &info);
        let fp = device.fingerprint().unwrap();
        (key, device, fp)
    }

    #[test]
    fn a_removed_issuer_cannot_admit_new_devices_through_an_old_snapshot() {
        let (a, da, fa) = signer("first");
        let (b, db, fb) = signer("second");
        let (_, _, fc) = signer("late");
        let (circle, root) = Signed::issue(
            &da,
            &a,
            "",
            "",
            Change::Create {
                name: "family".into(),
                expires: None,
                nonce: nonce().unwrap(),
            },
        )
        .unwrap();
        let extend =
            |fp: String| Signed::issue(&da, &a, &circle, &circle, Change::Extend { fp }).unwrap();
        let (grant, member) = extend(fb.clone());
        let mut board = Board::default();
        board
            .merge(
                &circle,
                Records::from([(circle.clone(), root), (grant.clone(), member)]),
                &fb,
            )
            .unwrap();
        let removal = Signed::issue(&db, &b, &circle, &grant, board.block(&fa)).unwrap();
        let delayed = extend(fc.clone());
        let mut reverse = board.clone();
        for change in [removal.clone(), delayed.clone()] {
            board.merge(&circle, Records::from([change]), &fb).unwrap();
        }
        for change in [delayed, removal] {
            reverse
                .merge(&circle, Records::from([change]), &fb)
                .unwrap();
        }
        assert_eq!(board.active, reverse.active);
        assert!(board.live(&fb));
        assert!(!board.live(&fa));
        assert!(!board.live(&fc));
    }

    #[test]
    fn withdrawn_content_cannot_return_via_an_old_or_altered_snapshot() {
        let (identity, author, me) = signer("writer");
        let (circle, root) = Signed::issue(
            &author,
            &identity,
            "",
            "",
            Change::Create {
                name: "family".into(),
                expires: None,
                nonce: nonce().unwrap(),
            },
        )
        .unwrap();
        let issue = |change| Signed::issue(&author, &identity, &circle, &circle, change).unwrap();
        let (key, post) = issue(Change::Post(Card {
            name: "note".into(),
            files: vec![],
            slot: None,
            note: None,
            text: "hello".into(),
            size: 0,
            hash: None,
            preview: None,
            time: now(),
            nonce: nonce().unwrap(),
        }));
        let old = Records::from([(circle.clone(), root), (key.clone(), post.clone())]);
        let mut board = Board::default();
        board.merge(&circle, old.clone(), &me).unwrap();
        let recall = issue(Change::Recall { key: key.clone() });
        board.merge(&circle, Records::from([recall]), &me).unwrap();
        board.merge(&circle, old, &me).unwrap();
        assert!(board.cards.is_empty() && !board.records.contains_key(&key));
        let mut tampered = post;
        tampered.body.author.name = "forged".into();
        let id = tampered.id().unwrap();
        assert!(
            board
                .merge(&circle, Records::from([(id, tampered)]), &me)
                .is_err()
        );
    }
}
