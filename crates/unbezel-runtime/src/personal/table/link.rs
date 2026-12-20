use super::{
    Change, Records, Result, Tables, encode,
    log::{MAX_BYTES, nonce},
};
use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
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
    // Optional inventory is an optimization only. An old receiver sees an
    // empty delta, and a peer without a return route sends ordinary records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    have: Option<Vec<String>>,
}

const IDLE_CLOSE: &str = "table idle";
#[cfg(not(test))]
const IDLE: Duration = Duration::from_secs(60);
#[cfg(test)]
const IDLE: Duration = Duration::from_millis(750);

#[derive(Default)]
pub(super) struct Routes {
    nearby: HashMap<String, SocketAddr>,
    pub(super) parked: HashMap<String, SocketAddr>,
    demand: HashMap<String, String>,
    connecting: HashSet<String>,
    retries: HashMap<String, Instant>,
}

impl Routes {
    fn discover(&mut self, nearby: HashMap<String, SocketAddr>) {
        if self.nearby == nearby {
            return;
        }
        self.nearby = nearby;
        let address = |fp: &str| {
            let f = PeerFingerprint::from_hex(fp)?;
            self.nearby.get(&f.short_code().to_ascii_lowercase())
        };
        // A peer that disappears or moves networks must synchronize again.
        self.parked.retain(|fp, old| address(fp) == Some(old));
        self.demand.retain(|fp, _| self.parked.contains_key(fp));
        self.retries.retain(|fp, _| address(fp).is_some());
    }

    fn addr(&self, fp: &str) -> Option<SocketAddr> {
        let code = PeerFingerprint::from_hex(fp)?.short_code();
        self.nearby.get(&code.to_ascii_lowercase()).copied()
    }

    pub(super) fn wake(&mut self, fp: &str, circle: &str) -> bool {
        if !self.parked.contains_key(fp) {
            return false;
        }
        if self.connecting.contains(fp) {
            return true;
        }
        self.demand
            .entry(fp.to_owned())
            .or_insert_with(|| circle.to_owned());
        true
    }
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
                    have: None,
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
        let Delta {
            circle, records, ..
        } = delta;
        self.edit(|db| {
            let previous = db.get(&circle);
            let denied = "未授权的茶几同步";
            if session.table_only() && previous.is_none() && accepted.is_none() {
                return Err(denied.into());
            }
            if accepted.is_none()
                && let Some(board) = previous
                && board.knows(&fp)
                && board.knows(self.me())
                && records.keys().all(|id| board.records.contains_key(id))
            {
                return Ok(false);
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

    // Only independent guest connections may sleep. Both sides must know a
    // discovery route, and the inventory is limited to a currently shared table.
    async fn inventory(
        &self,
        session: &PeerSession,
        tx: &mut SendStream,
        rx: &mut RecvStream,
    ) -> Result<Option<HashSet<String>>> {
        let fp = session.remote_fingerprint().full_hex();
        if !session.table_only() || self.0.routes.lock().unwrap().addr(&fp).is_none() {
            return Ok(None);
        }
        let db = self.0.db.borrow().clone();
        let Some((circle, b)) = db.iter().find(|(_, b)| b.live(self.me()) && b.live(&fp)) else {
            return Ok(None);
        };
        let inventory = Delta {
            circle: circle.clone(),
            records: Records::new(),
            have: Some(b.records.keys().cloned().collect()),
        };
        let ((), mut first) = tokio::try_join!(send(tx, &inventory), read::<Delta>(rx, MAX_BYTES))?;
        let known = first.have.take().and_then(|ids| {
            let board = db.get(&first.circle)?;
            (board.live(self.me()) && board.live(&fp)).then(|| {
                ids.into_iter()
                    .filter(|id| board.records.contains_key(id))
                    .collect()
            })
        });
        self.merge(session, first, None)?;
        Ok(known)
    }

    async fn write_catalog(
        &self,
        session: &PeerSession,
        tx: &mut SendStream,
        mut sent: HashSet<String>,
        published: &mut Option<Arc<super::Replica>>,
    ) -> Result<()> {
        let fp = session.remote_fingerprint().full_hex();
        let mut updates = self.0.db.subscribe();
        loop {
            if !self.allowed(session) {
                return Err("设备已断开".into());
            }
            let snapshot = updates.borrow_and_update().clone();
            for (id, b) in snapshot.iter() {
                if published
                    .as_ref()
                    .and_then(|db| db.get(id))
                    .is_some_and(|old| Arc::ptr_eq(old, b))
                    || !b.knows(&fp)
                {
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
                    .filter(|(key, _)| !sent.contains(*key) && sent.insert((*key).clone()))
                    .map(|(k, r)| (k.clone(), r.clone()))
                    .collect();
                if !records.is_empty() {
                    send(
                        tx,
                        &Delta {
                            circle: id.clone(),
                            records,
                            have: None,
                        },
                    )
                    .await?;
                }
            }
            if session.table_only() && !snapshot.values().any(|b| b.live(self.me()) && b.live(&fp))
            {
                // Deliver a final removal without leaving an orphan connection.
                let _ = tx.finish();
                let _ = timeout(Duration::from_secs(2), tx.stopped()).await;
                return Ok(());
            }
            *published = Some(snapshot);
            updates.changed().await.map_err(|e| e.to_string())?;
        }
    }

    async fn read_catalog(&self, session: &PeerSession, rx: &mut RecvStream) -> Result<()> {
        loop {
            let delta = read(rx, MAX_BYTES).await?;
            self.merge(session, delta, None)?;
        }
    }

    async fn idle(session: &Arc<PeerSession>) {
        let mut last = session.stream_frames();
        loop {
            tokio::time::sleep(IDLE).await;
            let current = session.stream_frames();
            // The registry and run() each hold one reference. Both sides of
            // a transfer keep their own reference until delivery completes.
            if last == current && Arc::strong_count(session) == 2 {
                return;
            }
            last = current;
        }
    }

    async fn run(&self, session: PeerSession, mut tx: SendStream, mut rx: RecvStream) {
        if !self.allowed(&session) {
            return;
        }
        let fp = session.remote_fingerprint().full_hex();
        let Ok(Ok(known)) = timeout(
            Duration::from_secs(7),
            self.inventory(&session, &mut tx, &mut rx),
        )
        .await
        else {
            session.close("table negotiation failed");
            self.wake_failed(&fp);
            return;
        };
        if !self.allowed(&session) {
            return;
        }
        let can_sleep = known.is_some();
        let session = Arc::new(session);
        let old = {
            let mut peers = self.0.peers.lock().unwrap();
            // If both sides woke simultaneously, retain the same physical
            // connection at both ends regardless of completion order.
            if session.table_only()
                && let Some(other) = peers.get(&fp)
                && other.table_only()
                && !other.is_closed()
                && other.is_outbound() != session.is_outbound()
                && other.is_outbound() == (self.me() < fp.as_str())
            {
                session.close("duplicate table connection");
                return;
            }
            let mut routes = self.0.routes.lock().unwrap();
            routes.parked.remove(&fp);
            routes.demand.remove(&fp);
            peers.insert(fp.clone(), session.clone())
        };
        if let Some(old) = old
            && old.table_only()
        {
            old.close("table reconnected");
        }
        self.0.connected.notify_waiters();
        self.snapshot();
        let mut published = None;
        let idle = tokio::select! {
            _ = self.write_catalog(&session, &mut tx, known.unwrap_or_default(), &mut published) => false,
            _ = self.read_catalog(&session, &mut rx) => false,
            _ = self.serve(&session) => false,
            () = Self::idle(&session), if can_sleep => true,
        };
        let mut peers = self.0.peers.lock().unwrap();
        if peers.get(&fp).is_some_and(|s| Arc::ptr_eq(s, &session)) {
            peers.remove(&fp);
            let mut routes = self.0.routes.lock().unwrap();
            if can_sleep
                && (idle || session.remote_closed_with(IDLE_CLOSE.as_bytes()))
                && published.is_some_and(|last| Arc::ptr_eq(&last, &self.0.db.borrow()))
                && let Some(addr) = routes.addr(&fp)
            {
                routes.parked.insert(fp.clone(), addr);
            }
        }
        drop(peers);
        if session.table_only() {
            session.close(if idle {
                IDLE_CLOSE
            } else {
                "table disconnected"
            });
        }
        self.snapshot();
    }

    #[cfg(test)]
    pub(crate) fn parked(&self, fp: &str) -> bool {
        self.0.routes.lock().unwrap().parked.contains_key(fp)
    }

    fn wake_failed(&self, fp: &str) {
        if self.0.routes.lock().unwrap().parked.remove(fp).is_some() {
            self.0.connected.notify_waiters();
            self.snapshot();
        }
    }

    pub fn has_pending_sync(&self) -> bool {
        !self.0.routes.lock().unwrap().demand.is_empty()
    }

    pub fn refresh(&self, circle: Option<&str>) {
        let db = self.0.db.borrow().clone();
        let mut routes = self.0.routes.lock().unwrap();
        for (id, b) in db.iter() {
            if circle.is_none_or(|c| c == id) && b.live(self.me()) {
                for fp in b.active.keys() {
                    routes.wake(fp, id);
                }
            }
        }
        drop(routes);
        self.snapshot();
    }

    pub(super) async fn source_session(&self, fp: &str, circle: &str) -> Result<Arc<PeerSession>> {
        timeout(Duration::from_secs(9), async {
            loop {
                let ready = self.0.connected.notified();
                {
                    let peers = self.0.peers.lock().unwrap();
                    if let Some(s) = peers.get(fp).filter(|s| !s.is_closed()) {
                        return Ok(s.clone());
                    }
                    if !self.0.routes.lock().unwrap().wake(fp, circle) {
                        return Err("来源设备离线".into());
                    }
                }
                ready.await;
            }
        })
        .await
        .map_err(|_| "来源设备连接超时")?
    }

    async fn resume(
        &self,
        node: QuicNode,
        addr: SocketAddr,
        fp: String,
        circle: String,
    ) -> Result<()> {
        let session = node.connect_table(addr).await.map_err(|e| e.to_string())?;
        if !self.allowed(&session) || session.remote_fingerprint().full_hex() != fp {
            return Err("设备身份不匹配".into());
        }
        if self.0.peers.lock().unwrap().contains_key(&fp) {
            return Ok(());
        }
        let board = self
            .0
            .db
            .borrow()
            .get(&circle)
            .cloned()
            .ok_or("茶几不可用")?;
        let records: Records = if board.live(self.me()) && board.live(&fp) {
            board
                .records
                .iter()
                .filter(|(_, r)| !r.content())
                .map(|(k, r)| (k.clone(), r.clone()))
                .collect()
        } else {
            board.revocations(self.me(), &fp)
        };
        if records.is_empty() {
            return Err("茶几已不可用".into());
        }
        let (mut tx, mut rx) = session
            .table_stream(true)
            .await
            .map_err(|e| e.to_string())?;
        send(
            &mut tx,
            &Hello::Resume(Delta {
                circle,
                records,
                have: None,
            }),
        )
        .await?;
        if !read::<bool>(&mut rx, 32).await? {
            return Err("茶几连接被拒绝".into());
        }
        let this = self.clone();
        tokio::spawn(async move {
            this.run(session, tx, rx).await;
        });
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
        let peers = self.0.peers.lock().unwrap();
        let mut routes = self.0.routes.lock().unwrap();
        let was_parked = routes.parked.len();
        let enabled = !self.0.space.is_blocked();
        let discovered: HashMap<_, _> = if enabled {
            nearby
                .map(|(code, addr)| (code.to_ascii_lowercase(), addr))
                .collect()
        } else {
            HashMap::new()
        };
        routes.discover(discovered);
        if let Some(node) = node.filter(|_| enabled && !routes.nearby.is_empty()) {
            let instant = Instant::now();
            let mut due = std::mem::take(&mut routes.demand);
            for (circle, b) in db.iter().filter(|(_, b)| b.live(self.me())) {
                for fp in b.active.keys() {
                    if fp == self.me()
                        || peers.contains_key(fp)
                        || routes.parked.contains_key(fp)
                        || due.contains_key(fp)
                    {
                        continue;
                    }
                    let next = *routes.retries.entry(fp.clone()).or_insert_with(|| {
                        instant
                            + if self.me() < fp.as_str() {
                                Duration::ZERO
                            } else {
                                Duration::from_millis(900)
                            }
                    });
                    if next <= instant {
                        due.insert(fp.clone(), circle.clone());
                    }
                }
            }
            for (fp, circle) in due {
                if peers.contains_key(&fp) || self.0.space.has_seen(&fp) {
                    routes.parked.remove(&fp);
                    continue;
                }
                let Some(addr) = routes.addr(&fp) else {
                    continue;
                };
                if !routes.connecting.insert(fp.clone()) {
                    continue;
                }
                routes
                    .retries
                    .insert(fp.clone(), instant + Duration::from_secs(8));
                let this = self.clone();
                let node = node.clone();
                tokio::spawn(async move {
                    let result = timeout(
                        Duration::from_secs(7),
                        this.resume(node, addr, fp.clone(), circle),
                    )
                    .await;
                    this.0.routes.lock().unwrap().connecting.remove(&fp);
                    if !matches!(result, Ok(Ok(()))) {
                        this.wake_failed(&fp);
                    }
                });
            }
        }
        let changed = routes.parked.len() != was_parked;
        drop(routes);
        drop(peers);
        if changed {
            self.0.connected.notify_waiters();
            self.snapshot();
        }
    }
}
