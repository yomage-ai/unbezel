//! Shared signed listener and multi-peer desktop hub for Android, iOS and iPadOS.
//! Only native discovery supplies addresses. The hub owns all active connections.
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::JoinSet,
    time::{self, Instant, timeout},
};
use unbezel_proto::{
    DeviceId, DeviceInfo, Edge, ImageFormat, PROTOCOL_VERSION, PayloadId, PayloadKind,
    PermissionPolicy, ScreenCaptureRequest,
};
use unbezel_transport::{
    NodeIdentity, PeerSession, PersonalLink, QuicConfig, QuicNode, TrustStore,
};

use crate::{
    DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig, HubNotification, PlatformServices,
    mobile_link,
    personal::{
        PersonalSpace,
        table::Tables,
        updates::{UpdateInfo, UpdateTarget, Updates, now_ms},
    },
};

type Emit = Arc<dyn Fn(Value) + Send + Sync>;
type Result<T> = std::result::Result<T, String>;

#[derive(Deserialize)]
struct Address {
    code: String,
    addr: SocketAddr,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Request {
    ReportUpdate {
        info: UpdateInfo,
    },
    InstallUpdates {
        targets: Vec<UpdateTarget>,
    },
    Table {
        request: Value,
    },
    Nearby {
        peers: Vec<Address>,
    },
    Refresh,
    Pair {
        code: String,
        addr: SocketAddr,
    },
    Respond {
        token: u64,
        accept: bool,
    },
    Pause {
        fingerprint: String,
        paused: bool,
    },
    Remove {
        fingerprint: String,
    },
    Leave,
    Retry,
    Permission {
        allow: bool,
    },
    Publish,
    Paste {
        token: String,
    },
    File {
        target: String,
        path: PathBuf,
    },
    Take {
        token: u64,
    },
    Screen {
        target: String,
        request: u64,
    },
    Click {
        target: String,
        x: f32,
        y: f32,
        button: u8,
        count: u8,
    },
    Scroll {
        target: String,
        dx: f32,
        dy: f32,
    },
    Text {
        target: String,
        text: String,
    },
}

#[derive(Clone)]
pub struct MobileSpace {
    space: PersonalSpace,
    tx: mpsc::UnboundedSender<Request>,
    port: u16,
}

impl std::fmt::Debug for MobileSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MobileSpace")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl MobileSpace {
    /// Keep the original device identity on upgrades. Losing an enrolled
    /// identity must not silently replace it or permit legacy reconnection.
    pub fn load(path: &std::path::Path, id: &str) -> Result<(NodeIdentity, PersonalSpace)> {
        let roster = path.with_file_name("personal-space-v1.json");
        let identity = if roster.try_exists().map_err(|e| e.to_string())? {
            NodeIdentity::load_from_file(path)
        } else {
            NodeIdentity::load_or_create(path, id)
        }
        .map_err(|e| e.to_string())?;
        let space = PersonalSpace::open(roster, identity.clone())?;
        Ok((identity, space))
    }

    pub fn start(
        local: DeviceInfo,
        identity: NodeIdentity,
        space: PersonalSpace,
        services: PlatformServices,
        inbox: PathBuf,
        emit: impl Fn(Value) + Send + Sync + 'static,
    ) -> Result<Self> {
        // Native file pickers can outlive the engine. Do not reuse their
        // connection/approval tokens after a service or process restart.
        let mut seed = [0; 8];
        SystemRandom::new()
            .fill(&mut seed)
            .map_err(|e| e.to_string())?;
        let emit: Emit = Arc::new(emit);
        let events = emit.clone();
        let tables = Tables::open(
            space.clone(),
            &local,
            inbox.clone(),
            Arc::new(move |payload| {
                events(json!({"type":"personal","event":"table","payload":payload}));
            }),
        );
        let local_fp = identity.fingerprint().full_hex();
        let node = QuicNode::bind(
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            local.clone(),
            identity,
            TrustStore::allow_pairing_tofu(),
            QuicConfig {
                accept_personal_links: true,
                accept_table_links: true,
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
        let port = node.local_addr().map_err(|e| e.to_string())?.port();
        let mut config = HubConfig::new(Edge::Top, inbox);
        config.personal_space = Some(space.clone());
        config.allow_agent = false;
        config.permission_policy = PermissionPolicy::default();
        // Native clipboard callbacks publish explicit changes. Polling on foreground
        // would replay copies made offline and trigger system paste prompts.
        config.poll_local_clipboard = false;
        let hub =
            DeskHubRuntime::spawn(local.clone(), services, mpsc::unbounded_channel().1, config)?;
        let (tx, rx) = mpsc::unbounded_channel();
        let actor = Actor {
            local_fp,
            space: space.clone(),
            node,
            hub,
            local,
            emit,
            tables,
            peers: HashMap::new(),
            pending: None,
            next: u64::from_le_bytes(seed) >> 12,
            offers: HashMap::new(),
            clipboard: None,
            nearby: Vec::new(),
            retries: HashMap::new(),
            jobs: JoinSet::new(),
            pairing: false,
            update: UpdateInfo {
                current: unbezel_proto::APP_VERSION.into(),
                channel: "stable".into(),
                available: None,
                stage: unbezel_proto::UpdateStage::Idle,
                installable: false,
                at_ms: now_ms(),
            },
            last: Value::Null,
        };
        tokio::spawn(actor.run(rx));
        Ok(Self { space, tx, port })
    }

    pub fn migrated(&self) -> bool {
        self.space.has_history()
    }

    pub fn info(&self) -> Value {
        json!({
            "port": self.port, "protocol": PROTOCOL_VERSION, "history": self.migrated(),
        })
    }

    pub fn request(&self, raw: &str) -> Result<Value> {
        self.submit(raw, || {})
    }

    /// Stop a legacy session only when the user opts in on this device.
    pub fn submit(&self, raw: &str, stop_legacy: impl FnOnce()) -> Result<Value> {
        let command: Request = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        if matches!(
            command,
            Request::Pair { .. } | Request::Respond { accept: true, .. }
        ) {
            stop_legacy();
        }
        self.tx.send(command).map_err(|_| "个人空间已停止")?;
        Ok(json!({"ok":true}))
    }
}

struct Approval {
    token: u64,
    session: PeerSession,
    expires: Instant,
}
struct Route {
    id: DeviceId,
    name: String,
    input: bool,
    generation: u64,
    key: String,
}
struct Retry {
    next: Option<Instant>,
    failures: u32,
    addr: SocketAddr,
}
struct Offer {
    route: String,
    id: PayloadId,
}
enum Job {
    Admission {
        manual: bool,
        dial: Option<String>,
        result: Box<Result<PeerSession>>,
    },
    Reply {
        route: String,
        value: Value,
    },
}
struct Actor {
    local_fp: String,
    local: DeviceInfo,
    space: PersonalSpace,
    node: QuicNode,
    hub: DeskHubHandle,
    emit: Emit,
    tables: Tables,
    peers: HashMap<String, Route>,
    pending: Option<Approval>,
    next: u64,
    nearby: Vec<Address>,
    retries: HashMap<String, Retry>,
    jobs: JoinSet<Job>,
    pairing: bool,
    offers: HashMap<u64, (Offer, usize)>,
    clipboard: Option<Offer>,
    update: UpdateInfo,
    last: Value,
}

impl Actor {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Request>) {
        let mut tick = time::interval(Duration::from_millis(400));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut revision = self.space.revision();
        let mut reports = self.space.report_revision();
        let mut expiry = time::interval(Duration::from_secs(30));
        expiry.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        self.report_update();
        self.tables.snapshot();
        self.snapshot();
        loop {
            tokio::select! {
                request = rx.recv() => {
                    let Some(request) = request else { break };
                    if let Err(error) = self.command(request) {
                        self.error(&error);
                    }
                }
                incoming = self.node.accept() => match incoming {
                    Ok(Some(session)) => self.accept(session),
                    Ok(None) => break,
                    Err(_) => continue,
                },
                Some(note) = self.hub.notifications.recv() => self.note(note),
                Some(result) = self.jobs.join_next(), if !self.jobs.is_empty() => {
                    if let Ok(job) = result {
                        self.complete(job);
                    }
                }
                _ = tick.tick() => self.tick(),
                _ = expiry.tick() => self.snapshot(),
            }
            if revision != self.space.revision() {
                revision = self.space.revision();
                self.report_update();
                self.reconcile();
            }
            if reports != self.space.report_revision() {
                reports = self.space.report_revision();
                self.snapshot();
            }
        }
        self.jobs.abort_all();
        self.node.close("mobile service stopped");
        let _ = self.hub.shutdown().await;
    }

    fn error(&self, message: &str) {
        (self.emit)(json!({"type":"personal","event":"error","message":message}));
    }

    fn report_update(&self) {
        if let Err(error) = self.space.publish_update(&self.update) {
            self.error(&error);
        }
    }

    fn updates(&self) -> Updates {
        self.space.updates(
            self.local.id.as_str(),
            self.local.platform,
            &self.update,
            now_ms(),
            |fp| self.peers.get(fp).map(|route| route.generation),
        )
    }

    fn install_updates(&self, targets: &[UpdateTarget]) -> Result<()> {
        let view = self.updates();
        let mut sent = 0;
        for row in view.confirmed(targets) {
            let Some(target) = &row.target else { continue };
            let Some(peer) = self.peers.get(&row.fingerprint) else {
                continue;
            };
            if !self.space.allows(&row.fingerprint) || peer.generation != target.generation {
                continue;
            }
            self.hub
                .client()
                .for_connection(peer.id.clone(), peer.generation)
                .trigger_remote_update(peer.id.clone(), target.request())?;
            sent += 1;
        }
        if sent != targets.len() {
            return Err("已跳过状态变化的设备，请重新检查".into());
        }
        Ok(())
    }

    fn snapshot(&mut self) {
        let mut devices = Vec::new();
        for member in self.space.devices() {
            let code = unbezel_transport::PeerFingerprint::from_hex(&member.fingerprint)
                .map(|p| p.short_code());
            let route = self
                .peers
                .get(&member.fingerprint)
                .filter(|_| !member.paused);
            devices.push(json!({
                "fingerprint": member.fingerprint, "code": code,
                "name": route.map_or(&member.name, |r| &r.name), "platform": member.platform,
                "paused": member.paused, "route": route.map(|r| &r.key),
                "input": route.is_some_and(|r| r.input), "id": route.map(|r| &r.id)
            }));
        }
        let pending = self.pending.as_ref().map(|p| {
            json!({
                "token": p.token, "name": p.session.remote_device().name,
                "code": p.session.remote_fingerprint().short_code(),
            })
        });
        let clip = self
            .clipboard
            .as_ref()
            .map(|o| format!("{}:{}", o.route, o.id.0));
        let updates = self.updates();
        let details = updates
            .devices
            .iter()
            .map(|row| {
                let mut line = row.version_line(if row.local { "本机" } else { &row.name });
                line.push_str(" · ");
                line.push_str(row.label());
                if row.paused {
                    line.push_str(" · 已暂停");
                } else if !row.online {
                    line.push_str(" · 离线");
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let value = json!({
            "type": "personal", "event": "roster",
            "updates": { "summary": updates.summary(), "details": details, "targets": updates.targets(),
                         "found": updates.found, "ready": updates.ready }, "members": devices,
            "joined": self.space.joined(), "history": self.space.has_history(),
            "blocked": self.space.is_blocked(), "pending": pending, "pairing": self.pairing,
            "remaining": self.space.pending_receipts().len(), "clipboard": clip,
        });
        if value != self.last {
            (self.emit)(value.clone());
            self.last = value;
        }
    }

    fn accept(&mut self, session: PeerSession) {
        if session.table_only() {
            self.tables.attach(session);
            return;
        }
        match session.personal_link() {
            Some(PersonalLink::Resume) if self.space.has_history() => self.admit(session, false),
            Some(PersonalLink::Pair)
                if self.pending.is_none() && !self.pairing && !self.space.is_blocked() =>
            {
                self.next += 1;
                self.pending = Some(Approval {
                    token: self.next,
                    session,
                    expires: Instant::now() + Duration::from_secs(60),
                });
                self.snapshot();
            }
            _ => session.close("signed confirmation required or busy"),
        }
    }

    fn admit(&mut self, session: PeerSession, manual: bool) {
        let space = self.space.clone();
        let local = self.local.clone();
        self.pairing |= manual;
        self.jobs.spawn(async move {
            let result = admit(&local, &space, session).await;
            Job::Admission {
                manual,
                dial: None,
                result: Box::new(result),
            }
        });
    }

    fn dial(&mut self, addr: SocketAddr, expected: String, manual: bool) {
        let (node, local, space) = (self.node.clone(), self.local.clone(), self.space.clone());
        self.pairing |= manual;
        self.jobs.spawn(async move {
            let mode = if manual {
                PersonalLink::Pair
            } else {
                PersonalLink::Resume
            };
            let result = async {
                let session = timeout(Duration::from_secs(6), node.connect_personal(addr, mode))
                    .await
                    .map_err(|_| "连接超时，请确认两台设备都已升级")?
                    .map_err(|e| e.to_string())?;
                let fp = session.remote_fingerprint();
                let actual = if manual {
                    fp.short_code()
                } else {
                    fp.full_hex()
                };
                if !actual.eq_ignore_ascii_case(&expected) || session.personal_link() != Some(mode)
                {
                    session.close("identity changed");
                    return Err("设备身份已变化，请重新核对配对码".into());
                }
                admit(&local, &space, session).await
            }
            .await;
            Job::Admission {
                manual,
                dial: (!manual).then_some(expected),
                result: Box::new(result),
            }
        });
    }

    fn complete(&mut self, job: Job) {
        match job {
            Job::Admission {
                manual,
                dial,
                result,
            } => {
                if manual {
                    self.pairing = false;
                }
                if let Some(fp) = dial
                    && let Some(retry) = self.retries.get_mut(&fp)
                {
                    let delay = (1_u64 << retry.failures.min(5)).min(30);
                    retry.next = Some(Instant::now() + Duration::from_secs(delay));
                    retry.failures = retry.failures.saturating_add(1);
                }
                match *result {
                    Ok(session)
                        if self.space.allows(&session.peer_key()) && !session.is_closed() =>
                    {
                        self.tables.attach(session.clone());
                        let _ = self.hub.send(HubCommand::AddPeer {
                            session,
                            preferred_edge: None,
                            origin_mm: None,
                        });
                    }
                    Ok(session) => session.close("admission expired"),
                    Err(e) if manual => self.error(&e),
                    Err(_) => {}
                }
                self.snapshot();
            }
            Job::Reply { route, value } => {
                if self.route(&route).is_ok() {
                    (self.emit)(value);
                } else if value["event"] == "sent" {
                    self.error("接收设备已断开，无法确认文件发送结果");
                }
            }
        }
    }

    fn tick(&mut self) {
        self.tables.tick(
            Some(&self.node),
            self.nearby.iter().map(|a| (a.code.as_str(), a.addr)),
        );
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.session.is_closed() || p.expires <= Instant::now())
        {
            if let Some(p) = self.pending.take() {
                p.session.close("approval expired");
            }
            self.snapshot();
        }
        if !self.space.has_history() || self.space.is_blocked() {
            return;
        }
        let now = Instant::now();
        let pending = self.space.pending_receipts();
        let mut dials = Vec::new();
        for candidate in &self.nearby {
            let Some(fp) = self.space.reconnect_candidate(&candidate.code) else {
                continue;
            };
            if self.peers.contains_key(&fp) || (!self.space.joined() && !pending.contains(&fp)) {
                continue;
            }
            // Give one endpoint the first attempt. One-way discovery must still
            // work, so the other endpoint dials after a short grace period.
            let grace = if self.local_fp < fp {
                Duration::ZERO
            } else {
                Duration::from_millis(700)
            };
            let retry = self.retries.entry(fp.clone()).or_insert(Retry {
                next: Some(now + grace),
                failures: 0,
                addr: candidate.addr,
            });
            if retry
                .next
                .is_some_and(|next| next <= now || retry.addr != candidate.addr)
            {
                if retry.addr != candidate.addr {
                    retry.failures = 0;
                    retry.addr = candidate.addr;
                }
                retry.next = None;
                dials.push((candidate.addr, fp));
            }
        }
        for (addr, fp) in dials {
            self.dial(addr, fp, false);
        }
    }

    fn reconcile(&mut self) {
        self.tables.reconcile();
        self.peers.retain(|fp, peer| {
            if self.space.allows(fp) {
                return true;
            }
            if self.space.joined() || self.space.is_blocked() {
                let _ = self.hub.send(HubCommand::RemovePeer {
                    device_id: peer.id.clone(),
                });
            }
            false
        });
        self.prune();
        self.snapshot();
        self.tick();
    }

    fn prune(&mut self) {
        let online = |offer: &Offer| self.peers.values().any(|r| r.key == offer.route);
        self.offers.retain(|_, (offer, _)| online(offer));
        self.clipboard = self.clipboard.take().filter(online);
    }

    fn route(&self, key: &str) -> Result<&Route> {
        self.peers
            .iter()
            .find(|(fp, r)| r.key == key && self.space.allows(fp))
            .map(|(_, route)| route)
            .ok_or_else(|| "目标已离线或已重新连接，请重新选择".into())
    }

    fn connected(&mut self, peer: crate::HubPeerSnapshot, generation: u64) {
        let fp = peer.fingerprint;
        if !self.space.allows(&fp) {
            return;
        }
        self.retries.remove(&fp);
        self.next += 1;
        self.peers.insert(
            fp.clone(),
            Route {
                id: peer.device.id,
                generation,
                name: peer.device.name,
                input: peer.device.capabilities.input_inject,
                key: format!("{fp}/{}", self.next),
            },
        );
        self.prune();
    }

    fn note(&mut self, note: HubNotification) {
        match note {
            HubNotification::PersonalConnected { peer, generation } => {
                self.connected(peer, generation);
            }
            HubNotification::PeerDisconnected { device_id, .. } => {
                self.peers.retain(|_, r| r.id != device_id);
                self.prune();
            }
            HubNotification::ClipboardOfferReceived(offer) => {
                let Some(route) = self.peers.values().find(|r| r.id == offer.source) else {
                    return;
                };
                self.clipboard = Some(Offer {
                    route: route.key.clone(),
                    id: offer.id,
                });
            }
            HubNotification::ShelfParked(item) => {
                let Some(route) = self.peers.values().find(|r| r.id == item.offer.source) else {
                    return;
                };
                let PayloadKind::Files { entries } = item.offer.kind else {
                    return;
                };
                let Some(first) = entries.first() else { return };
                self.next += 1;
                self.offers.insert(
                    self.next,
                    (
                        Offer {
                            route: route.key.clone(),
                            id: item.offer.id,
                        },
                        entries.len(),
                    ),
                );
                (self.emit)(
                    json!({"type":"personal","event":"offer","token":self.next,"route":route.key,
                    "source":route.id,"name":first.relative_path,"bytes":item.offer.total_bytes,"count":entries.len()}),
                );
            }
            HubNotification::ShelfFileReceived {
                source,
                payload_id,
                relative_path,
                saved_path,
                bytes_transferred,
                blake3_hex,
                ..
            } => {
                let token = self
                    .offers
                    .iter()
                    .find(|(_, (o, _))| {
                        o.id == payload_id && self.route(&o.route).is_ok_and(|r| r.id == source)
                    })
                    .map(|(id, _)| *id);
                if let Some(token) = token
                    && let Some((_, remaining)) = self.offers.get_mut(&token)
                {
                    *remaining -= 1;
                    if *remaining == 0 {
                        self.offers.remove(&token);
                    }
                }
                (self.emit)(
                    json!({"type":"personal","event":"file","token":token,"name":relative_path,
                    "path":saved_path,"bytes":bytes_transferred,"hash":blake3_hex}),
                );
            }
            HubNotification::PersonalUpdateRequest {
                from,
                fingerprint,
                generation,
                request,
            } if request.check_only
                && self.space.allows(&fingerprint)
                && self
                    .peers
                    .get(&fingerprint)
                    .is_some_and(|p| p.id == from && p.generation == generation) =>
            {
                (self.emit)(json!({"type":"personal","event":"check_update"}));
            }
            HubNotification::Warning(e) => self.error(&e),
            _ => return,
        }
        self.snapshot();
    }

    fn command(&mut self, req: Request) -> Result<()> {
        match req {
            Request::ReportUpdate { mut info } => {
                // Mobile installation always requires local platform confirmation.
                info.installable = false;
                info.validate()?;
                self.update = info;
                self.report_update();
            }
            Request::InstallUpdates { targets } => self.install_updates(&targets)?,
            Request::Table { request } => self.tables.command(request, Some(self.node.clone())),
            Request::Nearby { peers } => {
                self.nearby = peers;
                self.tick();
            }
            Request::Refresh => {
                self.tables.snapshot();
                self.retries
                    .retain(|_, r| r.next.is_none() || r.failures == 0);
                self.last = Value::Null;
                self.tick();
            }
            Request::Pair { code, addr } => {
                if self.pairing || self.pending.is_some() {
                    return Err("请先完成当前配对".into());
                }
                if self.space.is_blocked() || code.is_empty() {
                    return Err("请先核对配对码和本机名册".into());
                }
                self.dial(addr, code, true);
            }
            Request::Respond { token, accept } => {
                if !self.pending.as_ref().is_some_and(|p| {
                    p.token == token && p.expires > Instant::now() && !p.session.is_closed()
                }) {
                    return Err("配对请求已失效".into());
                }
                let p = self.pending.take().ok_or("配对请求已失效")?;
                if accept {
                    self.admit(p.session, true);
                } else {
                    p.session.close("declined");
                }
            }
            Request::Pause {
                fingerprint,
                paused,
            } => {
                self.space.set_paused(&fingerprint, paused)?;
                if let Some(r) = self.retries.get(&fingerprint)
                    && r.next.is_some()
                {
                    self.retries.remove(&fingerprint);
                }
            }
            Request::Remove { fingerprint } => self.space.remove(&fingerprint)?,
            Request::Leave => self.space.leave()?,
            Request::Retry => self.space.retry_save()?,
            Request::Permission { allow } => {
                let policy = PermissionPolicy {
                    screenshot: allow,
                    input: allow && self.local.capabilities.input_inject,
                    clipboard: false,
                    ..PermissionPolicy::default()
                };
                self.hub.send(HubCommand::SetPermissionPolicy { policy })?;
            }
            Request::Publish => {
                self.clipboard = None;
                self.hub.send(HubCommand::PublishLocalClipboardNow)?;
            }
            Request::Paste { token } => {
                let offer = self
                    .clipboard
                    .as_ref()
                    .filter(|o| format!("{}:{}", o.route, o.id.0) == token)
                    .ok_or("剪贴板内容已变化")?;
                let route = self.route(&offer.route)?;
                self.hub
                    .client()
                    .for_connection(route.id.clone(), route.generation)
                    .send(HubCommand::PasteOffer {
                        source: route.id.clone(),
                        id: offer.id,
                    })?;
            }
            Request::Take { token } => {
                let (offer, _) = self.offers.get(&token).ok_or("文件已接收或来源已离线")?;
                let route = self.route(&offer.route)?;
                self.hub
                    .client()
                    .for_connection(route.id.clone(), route.generation)
                    .send(HubCommand::TakeShelfItem {
                        from: Some(route.id.clone()),
                        payload_id: offer.id,
                    })?;
            }
            request => self.task(request)?,
        }
        self.snapshot();
        Ok(())
    }

    fn task(&mut self, request: Request) -> Result<()> {
        let key = match &request {
            Request::File { target, .. }
            | Request::Screen { target, .. }
            | Request::Click { target, .. }
            | Request::Scroll { target, .. }
            | Request::Text { target, .. } => target.clone(),
            _ => return Err("未知设备操作".into()),
        };
        let route = self.route(&key)?;
        if !route.input && !matches!(request, Request::File { .. } | Request::Screen { .. }) {
            return Err("目标设备仅支持查看画面".into());
        }
        let id = route.id.clone();
        let client = self
            .hub
            .client()
            .for_connection(id.clone(), route.generation);
        self.jobs.spawn(async move {
            let mut value = match request {
                Request::File { path, .. } => {
                    let result = client.send_files_to_peer(id, Edge::Top, vec![path]).await;
                    json!({"event":"sent", "ok":result.is_ok(), "message":result.err()})
                }
                Request::Screen { request, .. } => {
                    let req = ScreenCaptureRequest {
                        request_id: 0,
                        region: None,
                        max_width: Some(1280),
                        format: ImageFormat::Png,
                    };
                    let result = client.capture_remote_screen(id, req).await;
                    let mut event = mobile_link::screenshot_event(result, request);
                    event["event"] = json!("screen");
                    event
                }
                command => {
                    let action = match command {
                        Request::Click {
                            x,
                            y,
                            button,
                            count,
                            ..
                        } => mobile_link::pointer_click_action(x, y, button, count),
                        Request::Scroll { dx, dy, .. } => {
                            mobile_link::pointer_scroll_action(dx, dy)
                        }
                        Request::Text { text, .. } => mobile_link::keyboard_type_text_action(text),
                        _ => unreachable!(),
                    };
                    let mut event =
                        mobile_link::action_event(client.exec_remote_action(id, action).await);
                    event["event"] = json!("input");
                    event
                }
            };
            value["type"] = json!("personal");
            value["route"] = json!(key);
            Job::Reply { route: key, value }
        });
        Ok(())
    }
}

async fn admit(
    local: &DeviceInfo,
    space: &PersonalSpace,
    session: PeerSession,
) -> Result<PeerSession> {
    if session.remote_device().id == local.id {
        session.close("duplicate local name");
        return Err("两台设备同名，请先修改设备名".into());
    }
    space.admit(&session, local).await?;
    Ok(session)
}

#[cfg(test)]
mod tests;
