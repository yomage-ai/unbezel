use super::{
    Change, Records, Result, Tables, encode,
    log::{MAX_BYTES, nonce},
};
use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::oneshot, time::timeout};
use unbezel_transport::{PeerFingerprint, PeerSession, QuicNode};

#[derive(Serialize, Deserialize)]
enum Hello {
    Personal,
    Invite {
        circle: String,
        name: String,
        expires: Option<u64>,
    },
    Resume(Delta),
}

#[derive(Serialize, Deserialize)]
struct Delta {
    circle: String,
    records: Records,
}

pub(super) async fn send(tx: &mut SendStream, data: &impl Serialize) -> Result<()> {
    let bytes = encode(data)?;
    if bytes.len() > MAX_BYTES {
        return Err("茶几目录过大".into());
    }
    tx.write_all(&(bytes.len() as u32).to_be_bytes())
        .await
        .map_err(|e| e.to_string())?;
    tx.write_all(&bytes).await.map_err(|e| e.to_string())
}

pub(super) async fn read<T: DeserializeOwned>(rx: &mut RecvStream, limit: usize) -> Result<T> {
    let mut len = [0; 4];
    rx.read_exact(&mut len).await.map_err(|e| e.to_string())?;
    let len = u32::from_be_bytes(len) as usize;
    if len > limit {
        return Err("茶几消息过大".into());
    }
    let mut bytes = vec![0; len];
    rx.read_exact(&mut bytes).await.map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

impl Tables {
    pub(super) fn allowed(&self, session: &PeerSession) -> bool {
        let fp = session.remote_fingerprint().full_hex();
        fp != self.me()
            && self.0.load_error.is_none()
            && !self.0.space.is_blocked()
            && if session.table_only() {
                !self.0.space.has_seen(&fp)
            } else {
                session.personal_link().is_some() && self.0.space.allows(&fp)
            }
    }

    pub fn attach(&self, session: PeerSession) {
        self.accept(session, true);
    }

    /// Trusted-only listeners may resume a known table but not invite someone new.
    pub fn accept(&self, session: PeerSession, allow_invites: bool) {
        let this = self.clone();
        tokio::spawn(async move {
            let start = async {
                let (mut tx, mut rx) = session
                    .table_stream(session.is_outbound())
                    .await
                    .map_err(|e| e.to_string())?;
                if session.table_only() {
                    this.incoming(&session, &mut tx, &mut rx, allow_invites)
                        .await?;
                } else {
                    send(&mut tx, &Hello::Personal).await?;
                    if !matches!(read::<Hello>(&mut rx, 1024).await?, Hello::Personal) {
                        return Err("茶几握手不匹配".into());
                    }
                }
                Ok::<_, String>((tx, rx))
            };
            match timeout(Duration::from_secs(75), start).await {
                Ok(Ok((tx, rx))) => this.run(session, tx, rx).await,
                _ if session.table_only() => session.close("table request declined"),
                _ => {}
            }
        });
    }

    async fn incoming(
        &self,
        session: &PeerSession,
        tx: &mut SendStream,
        rx: &mut RecvStream,
        allow_invites: bool,
    ) -> Result<()> {
        if !self.allowed(session) {
            return Err("设备不可用".into());
        }
        let remote = session.remote_fingerprint();
        match read(rx, MAX_BYTES).await? {
            Hello::Invite {
                circle,
                name,
                expires,
            } => {
                if !allow_invites
                    || circle.len() != 64
                    || name.len() > 256
                    || name.trim().is_empty()
                    || expires.is_some_and(|end| end <= super::log::now())
                    || self.board(&circle).is_ok()
                {
                    return Err("茶几邀请无效".into());
                }
                let token = blake3::hash(&nonce()?).to_hex().to_string();
                let (reply, approval) = oneshot::channel();
                {
                    let mut pending = self.0.pending.lock().unwrap();
                    if pending.is_some() {
                        return Err("正在处理其他邀请".into());
                    }
                    *pending = Some((token.clone(), reply));
                }
                self.event(&json!({"event":"invitation","expires":expires,"title":name,"token":token,"circle":circle,"addr":session.remote_addr().to_string(),
                    "name":session.remote_device().name.clone(),"code":remote.short_code()}));
                let accepted = matches!(
                    timeout(Duration::from_secs(60), approval).await,
                    Ok(Ok(true))
                );
                self.0.pending.lock().unwrap().take_if(|(t, _)| *t == token);
                self.event(&json!({"event":"dismiss","token":token}));
                send(tx, &accepted).await?;
                if !accepted {
                    let _ = tx.finish();
                    let _ = timeout(Duration::from_secs(1), tx.stopped()).await;
                    return Err("已拒绝".into());
                }
                let delta = read(rx, MAX_BYTES).await?;
                self.merge(session, delta, Some((&circle, &name, expires)))?;
                send(tx, &true).await?;
            }
            Hello::Resume(proof) => {
                self.merge(session, proof, None)?;
                send(tx, &true).await?;
            }
            Hello::Personal => return Err("茶几连接没有个人权限".into()),
        }
        Ok(())
    }

    pub(super) async fn invite(
        &self,
        node: QuicNode,
        circle: String,
        code: String,
        addr: SocketAddr,
    ) -> Result<()> {
        let b = self.board(&circle)?;
        if b.party(self.me()) != Some(&circle) {
            return Err("请由创建茶几的一方邀请成员".into());
        }
        let session = timeout(Duration::from_secs(8), node.connect_table(addr))
            .await
            .map_err(|_| "连接超时")?
            .map_err(|_| "对方未开启共享茶几")?;
        let remote = session.remote_fingerprint();
        let fp = remote.full_hex();
        if !self.allowed(&session)
            || !remote.short_code().eq_ignore_ascii_case(&code)
            || b.live(&fp)
        {
            return Err("设备身份不符或已加入茶几".into());
        }
        let exchange = async {
            let (mut tx, mut rx) = session
                .table_stream(true)
                .await
                .map_err(|e| e.to_string())?;
            send(
                &mut tx,
                &Hello::Invite {
                    circle: circle.clone(),
                    name: b.name.clone(),
                    expires: b.expires,
                },
            )
            .await?;
            self.event(&json!({"event":"message","circle":circle,"message":"已发出茶几邀请，等待对方同意"}));
            if !read::<bool>(&mut rx, 32).await? {
                return Err("对方已拒绝邀请".into());
            }
            if !self.allowed(&session) || self.board(&circle)?.live(&fp) {
                return Err("成员已变更".into());
            }
            self.append(
                &circle,
                Change::Invite {
                    fp,
                    label: session.remote_device().name.clone(),
                    nonce: nonce()?,
                },
            )?;
            send(
                &mut tx,
                &Delta {
                    circle: circle.clone(),
                    records: self.board(&circle)?.records.clone(),
                },
            )
            .await?;
            if !read::<bool>(&mut rx, 32).await? {
                return Err("未收到确认".into());
            }
            Ok::<_, String>((tx, rx))
        };
        let (tx, rx) = timeout(Duration::from_secs(70), exchange)
            .await
            .map_err(|_| "茶几邀请超时")??;
        self.event(&json!({"event":"message","circle":circle,"message":"对方已加入茶几"}));
        let this = self.clone();
        tokio::spawn(async move {
            this.run(session, tx, rx).await;
        });
        Ok(())
    }

    fn merge(
        &self,
        session: &PeerSession,
        delta: Delta,
        accepted: Option<(&str, &str, Option<u64>)>,
    ) -> Result<()> {
        if !self.allowed(session) {
            return Err("设备已断开".into());
        }
        let fp = session.remote_fingerprint().full_hex();
        let Delta { circle, records } = delta;
        self.edit(|db| {
            let previous = db.get(&circle);
            let denied = "未授权的茶几同步";
            if session.table_only() && previous.is_none() && accepted.is_none() {
                return Err(denied.into());
            }
            let mut board = previous.cloned().unwrap_or_default();
            let changed = Arc::make_mut(&mut board).merge(&circle, records, self.me())?;
            if let Some((id, name, expires)) = accepted {
                if id != circle
                    || name != board.name
                    || expires != board.expires
                    || board.party(&fp) != Some(&circle)
                    || !board.live(self.me())
                    || !board.live(&fp)
                {
                    return Err(denied.into());
                }
            } else if previous.is_none() {
                if !board.live(self.me()) || board.party(self.me()) != board.party(&fp) {
                    return Err(denied.into());
                }
            } else if !board.knows(&fp) || !board.knows(self.me()) {
                return Err(denied.into());
            }
            if !changed {
                return Ok(false);
            }
            db.insert(circle, board);
            self.update_members(db)?;
            Ok(true)
        })
    }

    async fn write_catalog(&self, session: &PeerSession, mut tx: SendStream) -> Result<()> {
        let fp = session.remote_fingerprint().full_hex();
        let mut updates = self.0.db.subscribe();
        let mut sent = HashSet::new();
        loop {
            if !self.allowed(session) {
                return Err("设备已断开".into());
            }
            let snapshot = updates.borrow_and_update().clone();
            for (id, b) in snapshot.iter() {
                if !b.knows(&fp) {
                    continue;
                }
                let content = b.live(self.me()) && b.live(&fp);
                let revocations;
                let entries = if content {
                    &b.records
                } else {
                    revocations = b.revocations(self.me(), &fp);
                    &revocations
                };
                let records: Records = entries
                    .iter()
                    .filter(|(key, _)| sent.insert((*key).clone()))
                    .map(|(k, r)| (k.clone(), r.clone()))
                    .collect();
                if !records.is_empty() {
                    send(
                        &mut tx,
                        &Delta {
                            circle: id.clone(),
                            records,
                        },
                    )
                    .await?;
                }
            }
            updates.changed().await.map_err(|e| e.to_string())?;
        }
    }

    async fn read_catalog(&self, session: &PeerSession, rx: &mut RecvStream) -> Result<()> {
        loop {
            let delta = read(rx, MAX_BYTES).await?;
            self.merge(session, delta, None)?;
        }
    }

    async fn run(&self, session: PeerSession, tx: SendStream, mut rx: RecvStream) {
        if !self.allowed(&session) {
            return;
        }
        let fp = session.remote_fingerprint().full_hex();
        let session = Arc::new(session);
        let old = self
            .0
            .peers
            .lock()
            .unwrap()
            .insert(fp.clone(), session.clone());
        if let Some(old) = old
            && old.table_only()
        {
            old.close("table reconnected");
        }
        self.snapshot();
        tokio::select! {
            _=self.write_catalog(&session,tx)=>{},
            _=self.read_catalog(&session, &mut rx)=>{},
            _=self.serve(&session)=>{},
        }
        if session.table_only() {
            session.close("table disconnected");
        }
        let mut peers = self.0.peers.lock().unwrap();
        if peers.get(&fp).is_some_and(|s| Arc::ptr_eq(s, &session)) {
            peers.remove(&fp);
        }
        drop(peers);
        self.snapshot();
    }

    async fn resume(
        &self,
        node: QuicNode,
        addr: SocketAddr,
        fp: String,
        circle: String,
    ) -> Result<()> {
        let session = node.connect_table(addr).await.map_err(|e| e.to_string())?;
        if !self.allowed(&session)
            || session.remote_fingerprint().full_hex() != fp
            || self.0.peers.lock().unwrap().contains_key(&fp)
        {
            return Ok(());
        }
        let board = self.board(&circle)?;
        if !board.live(&fp) {
            return Ok(());
        }
        let mut records = board.records.clone();
        records.retain(|_, r| !r.content());
        let (mut tx, mut rx) = session
            .table_stream(true)
            .await
            .map_err(|e| e.to_string())?;
        send(&mut tx, &Hello::Resume(Delta { circle, records })).await?;
        if read::<bool>(&mut rx, 32).await? {
            let this = self.clone();
            tokio::spawn(async move {
                this.run(session, tx, rx).await;
            });
        }
        Ok(())
    }

    pub fn tick<'a>(
        &self,
        node: Option<&QuicNode>,
        nearby: impl Iterator<Item = (&'a str, SocketAddr)>,
    ) {
        let db = self.0.db.borrow().clone();
        if db
            .values()
            .any(|b| b.active.contains_key(self.me()) && !b.live(self.me()))
        {
            let result = self.edit(|db| {
                for board in db
                    .values_mut()
                    .filter(|b| b.active.contains_key(self.me()) && !b.live(self.me()))
                {
                    let board = Arc::make_mut(board);
                    board.records.retain(|_, r| !r.content());
                    board.cards.clear();
                    board.layout.clear();
                    board.active.clear();
                }
                Ok(true)
            });
            if let Err(e) = result {
                self.message(&e);
            }
        }
        let Some(node) = node else { return };
        if db.is_empty() || self.0.space.is_blocked() {
            return;
        }
        let peers = self.0.peers.lock().unwrap();
        let mut retries = self.0.retries.lock().unwrap();
        let instant = Instant::now();
        for (code, addr) in nearby {
            let found = db
                .iter()
                .filter(|(_, b)| b.live(self.me()))
                .find_map(|(circle, b)| {
                    b.active
                        .keys()
                        .find(|fp| {
                            *fp != self.me()
                                && !self.0.space.has_seen(fp)
                                && PeerFingerprint::from_hex(fp)
                                    .is_some_and(|f| f.short_code().eq_ignore_ascii_case(code))
                        })
                        .map(|fp| (circle.clone(), fp.clone()))
                });
            let Some((circle, fp)) = found else {
                continue;
            };
            if peers.contains_key(&fp) {
                continue;
            }
            let next = retries.entry(fp.clone()).or_insert(
                instant
                    + if self.me() < fp.as_str() {
                        Duration::ZERO
                    } else {
                        Duration::from_millis(900)
                    },
            );
            if *next > instant {
                continue;
            }
            *next = instant + Duration::from_secs(8);
            let this = self.clone();
            let node = node.clone();
            tokio::spawn(async move {
                let _ = timeout(Duration::from_secs(7), this.resume(node, addr, fp, circle)).await;
            });
        }
    }
}
