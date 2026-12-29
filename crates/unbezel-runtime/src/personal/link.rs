//! One side stream per signed QUIC session. No application messages are
//! consumed here. The caller may add a session to the Hub only after `admit()`.
use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{sync::Arc, time::Duration};
use tokio::time::timeout;
use unbezel_proto::DeviceInfo;
use unbezel_transport::{PeerSession, PersonalLink};

use super::{
    MAX_BYTES, PersonalSpace, Receipts, Result, State,
    layout::{PortalSlotRecord, Position},
    roster::{Device, Ids, Record, Records, Roster, encode},
    updates::Report,
};

/// How long a departing device waits for a peer to apply its exit.
const EXIT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Serialize, Deserialize)]
struct Hello {
    device: Device,
    space: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    layouts: bool,
    #[serde(default)]
    reports: bool,
    accepted: bool,
    receipts: Receipts,
}

#[derive(Default, Serialize, Deserialize)]
struct Delta {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reports: Vec<Report>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    positions: Vec<Position>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    portal_slots: Vec<PortalSlotRecord>,
    records: Records,
    receipts: Receipts,
}

// Peers can share the same immutable state instead of cloning all receipts,
// screen positions and update reports on every change.
struct Published {
    roster: Arc<State>,
    positions: Option<Arc<State>>,
    portal_slots: Option<Arc<State>>,
    reports: Option<Arc<State>>,
}

async fn send(tx: &mut SendStream, value: &impl Serialize) -> Result<()> {
    let data = encode(value)?;
    if data.len() > MAX_BYTES {
        return Err("名册消息过大".into());
    }
    tx.write_all(&(data.len() as u32).to_be_bytes())
        .await
        .map_err(|e| e.to_string())?;
    tx.write_all(&data).await.map_err(|e| e.to_string())
}

async fn read<T: DeserializeOwned>(rx: &mut RecvStream) -> Result<T> {
    let mut header = [0; 4];
    rx.read_exact(&mut header)
        .await
        .map_err(|e| e.to_string())?;
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_BYTES {
        return Err("名册消息过大".into());
    }
    let mut data = vec![0; len];
    rx.read_exact(&mut data).await.map_err(|e| e.to_string())?;
    serde_json::from_slice(&data).map_err(|e| e.to_string())
}

impl PersonalSpace {
    /// Call only after both users have confirmed a Pair request, or for a
    /// Resume request (which can never create an admission).
    pub async fn admit(&self, session: &PeerSession, info: &DeviceInfo) -> Result<()> {
        let budget = if session.personal_link() == Some(PersonalLink::Pair) {
            70
        } else {
            12
        };
        let result = timeout(Duration::from_secs(budget), self.handshake(session, info))
            .await
            .unwrap_or_else(|_| Err("核对个人空间超时".into()));
        if result.is_err() {
            session.close("personal space admission failed");
        }
        result
    }

    async fn handshake(&self, session: &PeerSession, info: &DeviceInfo) -> Result<()> {
        let mode = session.personal_link().ok_or("对方不支持个人空间")?;
        let fp = session.remote_fingerprint().full_hex();
        if fp == self.owner {
            return Err("不能连接本机".into());
        }
        let start = self.state.borrow().clone();
        if start.paused.contains_key(&fp) || start.failed {
            return Err("已暂停或名册不可用".into());
        }
        let mut space = start.roster.space.clone();
        if mode == PersonalLink::Pair && !start.active(&self.owner) {
            space = None;
        }
        if mode == PersonalLink::Resume && space.is_none() {
            return Err("尚未加入个人空间".into());
        }
        let (mut tx, mut rx) = session.roster_stream().await.map_err(|e| e.to_string())?;
        let me = Hello {
            device: Device::local(&self.identity, info),
            space,
        };
        send(&mut tx, &me).await?;
        let other: Hello = read(&mut rx).await?;
        if other.device.fingerprint()? != fp
            || other.device.name != session.remote_device().id.as_str()
            || other.device.platform != session.remote_device().platform
        {
            return Err("对端成员身份与当前会话不符".into());
        }
        match mode {
            PersonalLink::Pair => {
                self.pair(&start, me, other, session.is_outbound(), &mut tx, &mut rx)
                    .await?;
            }
            PersonalLink::Resume if me.space != other.space => {
                return Err("设备属于不同个人空间".into());
            }
            PersonalLink::Resume => {}
        }

        let (sent, layouts, reports, roster) = self.synchronize(&fp, &mut tx, &mut rx).await?;
        // The initial membership exchange may carry a revocation. Never send
        // layout until *both* sides have confirmed current membership.
        let positions = if layouts {
            let snapshot = self.state.borrow().clone();
            let ours: Vec<_> = snapshot.layout.positions.values().collect();
            let ((), positions) = tokio::try_join!(send(&mut tx, &ours), read(&mut rx))?;
            self.ingest(Delta {
                reports: Vec::new(),
                records: Records::new(),
                receipts: Receipts::new(),
                positions,
                portal_slots: Vec::new(),
            })
            .await?;
            // Keep exactly what was sent. A concurrent edit must still be
            // published on the first pass through the live update loop.
            Some(snapshot)
        } else {
            None
        };
        let published = Published {
            roster,
            positions,
            portal_slots: layouts.then(Arc::default),
            reports: reports.then(Arc::default),
        };
        let admitted = self.state.borrow().clone();
        let space = self.clone();
        let session = session.clone();
        tokio::spawn(async move {
            let _ = space.follow(&admitted, &session, tx, rx, sent, published).await;
            session.close("personal space link ended");
        });
        Ok(())
    }

    // Called only after explicit confirmation at both ends. Exchange the
    // signed histories before proposing an admission. This recovers a lost
    // countersignature and ensures re-admissions include all known withdrawals.
    async fn pair(
        &self,
        start: &State,
        me: Hello,
        other: Hello,
        outbound: bool,
        tx: &mut SendStream,
        rx: &mut RecvStream,
    ) -> Result<()> {
        if me.space.is_some() && other.space.is_some() && me.space != other.space {
            return Err("设备属于不同个人空间，需先退出原空间".into());
        }
        let fp = other.device.fingerprint()?;
        let selected = me.space.or(other.space);
        let mut base = if selected.is_some() && selected == start.roster.space {
            start.roster.clone()
        } else {
            Roster::default()
        };
        let ((), peer_records) = tokio::try_join!(send(tx, &base.records), read::<Records>(rx))?;
        base.merge(peer_records)?;
        if base.space != selected {
            return Err("对方空间已变化".into());
        }
        let mine = base.members.contains_key(&self.owner);
        let theirs = base.members.contains_key(&fp);
        if !mine && !theirs && selected.is_some() {
            return Err("双方均已退出，请由有效成员添加设备".into());
        }
        if !mine || !theirs {
            let signed = if mine || (!theirs && outbound) {
                let proposal = base.proposal(&self.identity, me.device, other.device)?;
                send(tx, &proposal).await?;
                let signed: Record = read(rx).await?;
                if signed.id()? != proposal.id()? {
                    return Err("加入请求已变化".into());
                }
                signed
            } else {
                let signed = base.accept(read(rx).await?, &self.identity, &me.device, &fp)?;
                send(tx, &signed).await?;
                signed
            };
            base.merge([(signed.id()?, signed)].into())?;
        }
        self.commit(|s| {
            if s.roster.space != start.roster.space
                || s.active(&self.owner) != start.active(&self.owner)
                || s.paused.contains_key(&fp)
            {
                return Err("本机成员状态已变化，请重新确认".into());
            }
            if s.roster.space == base.space {
                s.roster.merge(base.records)?;
            } else {
                *s = State {
                    roster: base,
                    ..State::default()
                };
            }
            if !s.active(&self.owner) || !s.active(&fp) {
                return Err("加入记录已失效，请重新确认".into());
            }
            Ok(())
        })
    }

    async fn synchronize(
        &self,
        fp: &str,
        tx: &mut SendStream,
        rx: &mut RecvStream,
    ) -> Result<(Ids, bool, bool, Arc<State>)> {
        // A newcomer can introduce itself to a device that has not yet
        // received its admission. Unknown peers never receive our roster.
        let before = self.state.borrow().clone();
        let known = before.allows(fp);
        let mine = known.then(|| before.roster.records.keys().cloned().collect::<Ids>());
        let ((), remote) = tokio::try_join!(send(tx, &mine), read::<Option<Ids>>(rx))?;
        if !known && remote.is_none() {
            return Err("双方缺少成员证明".into());
        }
        let mut sent = remote.unwrap_or_default();
        let incoming = if known {
            let delta = before.delta(&mut sent, &Receipts::new());
            tokio::try_join!(send(tx, &delta), read::<Delta>(rx))?.1
        } else {
            read::<Delta>(rx).await?
        };
        if !incoming.positions.is_empty()
            || !incoming.reports.is_empty()
            || !incoming.portal_slots.is_empty()
        {
            return Err("成员确认前不能同步设备状态".into());
        }
        let received = incoming.records.keys().cloned().collect::<Ids>();
        self.ingest(incoming).await?;
        let current = self.state.borrow().clone();
        let accepted = self.allows(fp);
        if !known {
            let reply = if accepted {
                current.delta(&mut sent, &Receipts::new())
            } else {
                Delta {
                    reports: Vec::new(),
                    positions: Vec::new(),
                    portal_slots: Vec::new(),
                    records: Records::new(),
                    receipts: Receipts::new(),
                }
            };
            send(tx, &reply).await?;
        }
        // Even a rejected session may deliver an offline exit. Return only
        // this device's acknowledgements for records the sender already had.
        let saved = Saved {
            layouts: true,
            reports: true,
            accepted,
            receipts: current
                .receipts
                .iter()
                .filter_map(|(id, acks)| {
                    if !sent.contains(id) && !received.contains(id) {
                        return None;
                    }
                    Some((
                        id.clone(),
                        [(self.owner.clone(), acks.get(&self.owner)?.clone())].into(),
                    ))
                })
                .collect(),
        };
        let ((), reply) = tokio::try_join!(send(tx, &saved), read::<Saved>(rx))?;
        if !reply.receipts.is_empty() {
            self.ingest(Delta {
                reports: Vec::new(),
                positions: Vec::new(),
                portal_slots: Vec::new(),
                records: Records::new(),
                receipts: reply.receipts,
            })
            .await?;
        }
        if !accepted || !reply.accepted || !self.allows(fp) {
            let _ = tx.finish();
            let _ = timeout(Duration::from_secs(1), tx.stopped()).await;
            return Err("成员资格已失效或需要重新确认".into());
        }
        sent.extend(received);
        Ok((
            sent,
            reply.layouts,
            reply.reports,
            if known { before } else { current },
        ))
    }

    async fn ingest(&self, delta: Delta) -> Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        let space = self.clone();
        tokio::task::spawn_blocking(move || {
            space.commit(|s| {
                s.roster.merge(delta.records)?;
                s.apply_receipts(delta.receipts)?;
                s.apply_positions(delta.positions)?;
                s.apply_portal_slots(delta.portal_slots)?;
                s.apply_reports(delta.reports)
            })
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn follow(
        &self,
        admitted: &State,
        session: &PeerSession,
        mut tx: SendStream,
        mut rx: RecvStream,
        mut sent: Ids,
        mut published: Published,
    ) -> Result<()> {
        let fp = &session.remote_fingerprint().full_hex();
        let layouts = published.positions.is_some();
        let reports = published.reports.is_some();
        let mut updates = self.state.subscribe();
        let same_admission = |state: &State, id: &str| {
            state.roster.members.get(id).is_some_and(|member| {
                admitted
                    .roster
                    .members
                    .get(id)
                    .is_some_and(|old| member.admission == old.admission)
            })
        };
        let writer = async {
            loop {
                let state = Arc::clone(&updates.borrow_and_update());
                if !state.allows(fp)
                    || !same_admission(&state, fp)
                    || (state.active(&self.owner) && !same_admission(&state, &self.owner))
                {
                    return Err::<(), String>("设备已暂停或移除".into());
                }
                let delta = published.changes(&state, &mut sent, state.active(&self.owner));
                if !delta.is_empty() {
                    timeout(Duration::from_secs(10), send(&mut tx, &delta))
                        .await
                        .map_err(|_| "发送名册超时")??;
                }
                if !state.active(&self.owner) {
                    // An exit statement is the last thing this connection may send. Closing
                    // discards whatever the peer has not read yet, and a transport ACK does not
                    // prove it was read. The peer closes once it has applied the exit.
                    let _ = tx.finish();
                    let _ = timeout(EXIT_TIMEOUT, session.closed()).await;
                    return Ok(());
                }
                updates.changed().await.map_err(|e| e.to_string())?;
            }
        };
        let reader = async {
            loop {
                let delta: Delta = read(&mut rx).await?;
                if (!layouts && (!delta.positions.is_empty() || !delta.portal_slots.is_empty()))
                    || (!reports && !delta.reports.is_empty())
                {
                    return Err("双方尚未协商设备状态同步".into());
                }
                let current = self.state.borrow().clone();
                if !current.allows(fp)
                    || !same_admission(&current, fp)
                    || !same_admission(&current, &self.owner)
                {
                    return Err("成员已失效".into());
                }
                self.ingest(delta).await?;
            }
        };
        // A receipt can arrive immediately after we leave. The reader must
        // reject it, but must not cancel the writer's final withdrawal.
        tokio::pin!(writer);
        tokio::select! {
            result = &mut writer => result,
            result = reader => {
                if self.state.borrow().active(&self.owner) {
                    result
                } else {
                    writer.await
                }
            }
        }
    }
}

impl Delta {
    fn is_empty(&self) -> bool {
        self.records.is_empty()
            && self.receipts.is_empty()
            && self.positions.is_empty()
            && self.portal_slots.is_empty()
            && self.reports.is_empty()
    }
}

impl Published {
    fn changes(&mut self, state: &Arc<State>, sent: &mut Ids, active: bool) -> Delta {
        let mut delta = if self.roster.revision == state.revision {
            Delta::default()
        } else {
            state.delta(sent, &self.roster.receipts)
        };
        self.roster = state.clone();
        if !active {
            return delta;
        }
        if let Some(previous) = &mut self.positions {
            if previous.layout_revision != state.layout_revision {
                delta.positions = state
                    .layout
                    .positions
                    .iter()
                    .filter(|(id, p)| previous.layout.positions.get(*id) != Some(*p))
                    .map(|(_, p)| p.clone())
                    .collect();
            }
            *previous = state.clone();
        }
        if let Some(previous) = &mut self.portal_slots {
            if previous.layout_revision != state.layout_revision
                || previous.layout.portal_slots.len() != state.layout.portal_slots.len()
            {
                delta.portal_slots = state
                    .layout
                    .portal_slots
                    .iter()
                    .filter(|(k, r)| previous.layout.portal_slots.get(*k) != Some(*r))
                    .map(|(_, r)| r.clone())
                    .collect();
            }
            *previous = state.clone();
        }
        if let Some(previous) = &mut self.reports {
            // Persisted reports also need an initial send after restart,
            // when the in-memory revision is still zero.
            if previous.report_revision != state.report_revision
                || previous.reports.len() != state.reports.len()
            {
                delta.reports = state
                    .reports
                    .iter()
                    .filter(|(fp, r)| previous.reports.get(*fp) != Some(*r))
                    .map(|(_, r)| r.clone())
                    .collect();
            }
            *previous = state.clone();
        }
        delta
    }
}

impl State {
    fn delta(&self, sent: &mut Ids, published: &Receipts) -> Delta {
        let records = self
            .roster
            .records
            .iter()
            .filter(|(id, _)| !sent.contains(*id) && sent.insert((*id).clone()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        // A layout drag or report change must not resend the entire
        // withdrawal history to every live peer.
        let mut receipts = Receipts::new();
        if self.receipts != *published {
            for (id, acks) in &self.receipts {
                for (fp, ack) in acks {
                    if published.get(id).and_then(|sent| sent.get(fp)) != Some(ack) {
                        receipts
                            .entry(id.clone())
                            .or_default()
                            .insert(fp.clone(), ack.clone());
                    }
                }
            }
        }
        Delta {
            reports: Vec::new(),
            positions: Vec::new(),
            portal_slots: Vec::new(),
            records,
            receipts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personal::Receipt;

    #[test]
    fn unrelated_changes_do_not_replay_withdrawal_receipts() {
        let mut state = Arc::new(State::default());
        let ack = Receipt {
            admission: "member".into(),
            signature: "saved".into(),
        };
        Arc::make_mut(&mut state)
            .receipts
            .insert("withdrawal".into(), [("a".into(), ack.clone())].into());
        let mut published = Published {
            roster: state.clone(),
            positions: Some(state.clone()),
            portal_slots: Some(state.clone()),
            reports: Some(state.clone()),
        };
        let mut sent = Ids::new();
        Arc::make_mut(&mut state).layout_revision += 1;
        assert!(published.changes(&state, &mut sent, true).is_empty());
        let next = Arc::make_mut(&mut state);
        next.revision += 1;
        next.receipts
            .get_mut("withdrawal")
            .unwrap()
            .insert("b".into(), ack);
        let delta = published.changes(&state, &mut sent, true);
        let receipts = &delta.receipts["withdrawal"];
        assert!(receipts.contains_key("b") && !receipts.contains_key("a"));
        assert!(published.changes(&state, &mut sent, true).is_empty());
    }
}
