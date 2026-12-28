//! Shared signed listener and multi-peer desktop hub for Android, iOS and iPadOS.
//! Only native discovery supplies addresses. The hub owns all active connections.
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{self, Instant, timeout},
};
use unbezel_proto::{
    ControlMessage, DeviceId, DeviceInfo, DisplaySpec, Edge, ImageFormat, InlineClipboard, PROTOCOL_VERSION,
    PayloadId, PayloadKind, PayloadOffer, PermissionPolicy, ScreenCaptureRequest,
};
use unbezel_transport::{
    NodeIdentity, PeerSession, PersonalLink, QuicConfig, QuicNode, TrustStore,
    storage::write_atomic,
};

use crate::{
    DEFAULT_MOBILE_AUTO_CLIPBOARD_MAX_BYTES, DeskHubHandle, DeskHubRuntime, HubCommand, HubConfig,
    HubNotification, MAX_INLINE_CLIPBOARD_BYTES, PlatformServices, UnbezelLogStore,
    hub::{CLIPBOARD_INLINE_ACK_PREFIX, CLIPBOARD_INLINE_CAP_PROBE},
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
    Wake {
        background_ms: u64,
    },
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
        #[serde(default)]
        file_read: bool,
        #[serde(default)]
        file_write: bool,
        #[serde(default)]
        command_exec: bool,
        #[serde(default)]
        allowed_file_roots: Vec<String>,
    },
    Publish {
        #[serde(default)]
        sequence: Option<u64>,
    },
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

enum ActorCmd {
    Json(Request),
    Screen {
        display: DisplaySpec,
        active: bool,
    },
    PushOtp {
        code: String,
        sender: Option<String>,
        targets: Vec<(DeviceId, u64, String)>,
        expires_at: Instant,
        reply: oneshot::Sender<Vec<String>>,
    },
}

/// Outcome of a live or one-shot SMS OTP push across Personal Space peers.
#[derive(Debug, Clone, Default)]
pub struct OtpDeliveryReport {
    /// Lowercase full hex fingerprints of peers whose receipt was confirmed.
    pub confirmed_fps: Vec<String>,
    /// Eligible (non-paused) Personal Space members not yet confirmed.
    pub remaining_eligible: usize,
}

type LiveTargets = Arc<Mutex<Vec<(DeviceId, u64, String)>>>;

#[derive(Clone)]
pub struct MobileSpace {
    #[cfg(test)]
    tables: Tables,
    #[cfg(test)]
    initial_node: QuicNode,
    identity: NodeIdentity,
    space: PersonalSpace,
    live_targets: LiveTargets,
    logs: Arc<UnbezelLogStore>,
    tx: mpsc::UnboundedSender<ActorCmd>,
    port: Arc<AtomicU16>,
}

impl std::fmt::Debug for MobileSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MobileSpace")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

fn listen(local: &DeviceInfo, identity: &NodeIdentity) -> Result<(QuicNode, u16)> {
    let node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        local.clone(),
        identity.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::app_listener(),
    )
    .map_err(|e| e.to_string())?;
    let port = node.local_addr().map_err(|e| e.to_string())?.port();
    Ok((node, port))
}

impl MobileSpace {
    /// Keep the original device identity on upgrades. Losing an enrolled
    /// identity must not silently replace it.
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
        let (node, port) = listen(&local, &identity)?;
        let port = Arc::new(AtomicU16::new(port));
        let logs = Arc::new(UnbezelLogStore::in_memory_only());
        let mut config = HubConfig::new(Edge::Top, inbox);
        config.log_store = Some(logs.clone());
        config.personal_space = Some(space.clone());
        config.allow_agent = false;
        config.permission_policy = PermissionPolicy::default();
        // Native clipboard callbacks publish explicit changes. Polling on foreground
        // would replay copies made offline and trigger system paste prompts.
        config.poll_local_clipboard = false;
        config.auto_materialize_clipboard_max_bytes = DEFAULT_MOBILE_AUTO_CLIPBOARD_MAX_BYTES;
        let hub =
            DeskHubRuntime::spawn(local.clone(), services, mpsc::unbounded_channel().1, config)?;
        let (tx, rx) = mpsc::unbounded_channel();
        #[cfg(test)]
        let test_tables = tables.clone();
        #[cfg(test)]
        let initial_node = node.clone();
        let peer_addrs_path = space.path().with_file_name("personal-peer-addrs-v1.json");
        let peer_addrs = load_peer_addrs(&peer_addrs_path);
        let live_targets: LiveTargets = Arc::new(Mutex::new(Vec::new()));
        let actor = Actor {
            local_fp,
            space: space.clone(),
            node,
            identity: identity.clone(),
            port: port.clone(),
            logs: Arc::clone(&logs),
            retry_listener: None,
            admissions: JoinSet::new(),
            hub,
            local,
            emit,
            tables,
            peers: HashMap::new(),
            live_targets: Arc::clone(&live_targets),
            peer_addrs_path,
            peer_addrs,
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
        Ok(Self {
            #[cfg(test)]
            tables: test_tables,
            #[cfg(test)]
            initial_node,
            identity,
            space,
            live_targets,
            logs,
            tx,
            port,
        })
    }

    pub fn record_log(&self, level: &str, subsystem: &str, message: impl Into<String>) {
        self.logs.record(level, subsystem, message);
    }

    pub fn space(&self) -> PersonalSpace {
        self.space.clone()
    }

    pub fn identity(&self) -> NodeIdentity {
        self.identity.clone()
    }

    pub fn has_history(&self) -> bool {
        self.space.has_history()
    }

    pub fn info(&self) -> Value {
        json!({
            "port": self.port.load(Ordering::Relaxed),
            "protocol": PROTOCOL_VERSION, "history": self.has_history(),
        })
    }

    pub fn request(&self, raw: &str) -> Result<Value> {
        let command: Request = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        self.tx
            .send(ActorCmd::Json(command))
            .map_err(|_| "个人空间已停止")?;
        Ok(json!({"ok":true}))
    }

    /// The phone was turned, folded, or its screen went on or off.
    pub fn set_screen(&self, display: DisplaySpec, active: bool) -> Result<()> {
        if !display.is_valid() {
            return Err("屏幕尺寸无效".into());
        }
        self.tx
            .send(ActorCmd::Screen { display, active })
            .map_err(|_| "个人空间已停止".into())
    }

    /// Sends an SMS verification code to currently connected Personal peers using pinned
    /// connection generations and bounded ordered-stream delivery acknowledgments.
    pub async fn push_otp_confirmed(
        &self,
        code: String,
        sender: Option<String>,
    ) -> Result<OtpDeliveryReport> {
        if code.is_empty() || code.len() > MAX_INLINE_CLIPBOARD_BYTES {
            return Err("验证码长度无效".into());
        }
        if !self.space.joined() || self.space.is_blocked() {
            return Ok(OtpDeliveryReport::default());
        }
        // Snapshot exact eligible `(device_id, conn_gen, fingerprint)` targets at request
        // acceptance time so a connection that replaces a peer while this command waits in
        // the actor queue cannot receive an earlier OTP.
        let targets: Vec<(DeviceId, u64, String)> = self
            .live_targets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(_, _, fp)| self.space.allows(fp))
            .cloned()
            .collect();
        if targets.is_empty() {
            let remaining_eligible = self
                .space
                .devices()
                .into_iter()
                .filter(|m| !m.paused)
                .count();
            return Ok(OtpDeliveryReport {
                confirmed_fps: Vec::new(),
                remaining_eligible,
            });
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        let expires_at = Instant::now() + Duration::from_secs(3);
        self.tx
            .send(ActorCmd::PushOtp {
                code,
                sender,
                targets,
                expires_at,
                reply: reply_tx,
            })
            .map_err(|_| "个人空间已停止")?;
        let confirmed_fps = timeout(Duration::from_millis(2200), reply_rx)
            .await
            .map_err(|_| "推送验证码超时".to_owned())?
            .map_err(|_| "个人空间已停止".to_owned())?
            .into_iter()
            .map(|fp| fp.to_ascii_lowercase())
            .collect::<Vec<_>>();
        let confirmed_set: HashSet<&str> = confirmed_fps.iter().map(String::as_str).collect();
        let remaining_eligible = self
            .space
            .devices()
            .into_iter()
            .filter(|m| {
                !m.paused && !confirmed_set.contains(m.fingerprint.to_ascii_lowercase().as_str())
            })
            .count();
        Ok(OtpDeliveryReport {
            confirmed_fps,
            remaining_eligible,
        })
    }

    /// Sends an SMS verification code to all currently connected Personal peers using 1-RTT
    /// inline clipboard delivery (falling back to lazy offer for older peers).
    /// Returns the number of online Personal peers that confirmed receipt.
    pub async fn push_otp(&self, code: String, sender: Option<String>) -> Result<usize> {
        Ok(self.push_otp_confirmed(code, sender).await?.confirmed_fps.len())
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
struct ClipboardOfferState {
    route: String,
    id: PayloadId,
    auto_sync: bool,
    materialized: bool,
    bytes: u64,
    mimes: Vec<String>,
}
enum Job {
    Admission {
        manual: bool,
        dial: Option<String>,
        dial_addr: Option<SocketAddr>,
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
    identity: NodeIdentity,
    port: Arc<AtomicU16>,
    logs: Arc<UnbezelLogStore>,
    retry_listener: Option<Instant>,
    admissions: JoinSet<Job>,
    hub: DeskHubHandle,
    emit: Emit,
    tables: Tables,
    peers: HashMap<String, Route>,
    live_targets: LiveTargets,
    peer_addrs_path: PathBuf,
    peer_addrs: HashMap<String, Vec<SocketAddr>>,
    pending: Option<Approval>,
    next: u64,
    nearby: Vec<Address>,
    retries: HashMap<String, Retry>,
    jobs: JoinSet<Job>,
    pairing: bool,
    offers: HashMap<u64, (Offer, std::collections::HashSet<String>)>,
    clipboard: Option<ClipboardOfferState>,
    update: UpdateInfo,
    last: Value,
}

impl Actor {
    fn set_screen(&mut self, display: DisplaySpec, active: bool) {
        let hub = self.hub.client();
        if self.local.display != display {
            self.local.display = display;
            let _ = hub.update_local_display(display);
        }
        let _ = hub.set_screen_active(active);
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<ActorCmd>) {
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
                cmd = rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    match cmd {
                        ActorCmd::Json(request) => {
                            if let Err(error) = self.command(request) {
                                self.error(&error);
                            }
                        }
                        ActorCmd::Screen { display, active } => self.set_screen(display, active),
                        ActorCmd::PushOtp {
                            code,
                            sender,
                            targets,
                            expires_at,
                            reply,
                        } => {
                            if reply.is_closed()
                                || Instant::now() >= expires_at
                                || !self.space.joined()
                                || self.space.is_blocked()
                            {
                                let _ = reply.send(Vec::new());
                            } else {
                                let valid_targets: Vec<(DeviceId, u64, String)> = targets
                                    .into_iter()
                                    .filter(|(id, generation, fp)| {
                                        self.space.allows(fp)
                                            && self.peers.get(fp).is_some_and(|route| {
                                                route.id == *id && route.generation == *generation
                                            })
                                    })
                                    .collect();
                                if valid_targets.is_empty() {
                                    let _ = reply.send(Vec::new());
                                } else {
                                    self.clipboard = None;
                                    let _ = self.hub.send(HubCommand::PublishInlineClipboard {
                                        text: code,
                                        sensitive: true,
                                        label: sender,
                                        targets: Some(valid_targets),
                                        expires_at: Some(expires_at.into_std()),
                                        ack_reply: Some(reply),
                                    });
                                    self.snapshot();
                                }
                            }
                        }
                    }
                }
                incoming = self.node.accept(), if self.retry_listener.is_none() => match incoming {
                    Ok(Some(session)) => self.accept(session),
                    Ok(None) if self.local.platform == unbezel_proto::Platform::Ios => {
                        // A closed socket must not terminate the actor that receives the next wake.
                        self.retry_listener = Some(Instant::now());
                    }
                    Ok(None) => break,
                    Err(_) => continue,
                },
                Some(note) = self.hub.notifications.recv() => self.note(note),
                Some(Ok(job)) = self.admissions.join_next(), if !self.admissions.is_empty() => {
                    self.complete(job);
                }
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
        self.admissions.abort_all();
        self.jobs.abort_all();
        self.node.close("mobile service stopped");
        let _ = self.hub.shutdown().await;
    }

    fn error(&self, message: &str) {
        (self.emit)(json!({"type":"personal","event":"error","message":message}));
    }

    fn announce_listener(&self) {
        (self.emit)(json!({
            "type":"personal","event":"listener","port":self.port.load(Ordering::Relaxed)
        }));
    }

    fn wake(&mut self, background_ms: u64) {
        // Swift measures wall time, including time for which the process
        // was frozen. A brief app switch should not interrupt a live transfer.
        self.nearby.clear();
        if self.retry_listener.is_some()
            || background_ms >= crate::hub::IDLE_TIMEOUT_MS
            || (self.peers.is_empty() && self.pending.is_none() && !self.pairing)
        {
            self.renew_listener();
        } else {
            self.announce_listener();
        }
    }

    fn renew_listener(&mut self) {
        // Bind first. The previous port must not be published if iOS invalidated
        // the sockets during suspension. Keep the hub, signed roster and tables.
        let (node, port) = match listen(&self.local, &self.identity) {
            Ok(bound) => bound,
            Err(error) => {
                self.retry_listener = Some(Instant::now() + Duration::from_secs(3));
                self.logs.record(
                    "warn",
                    "network",
                    format!("重新监听失败，稍后重试：{error}"),
                );
                return;
            }
        };
        self.node.close("mobile network resumed");
        self.node = node;
        self.retry_listener = None;
        self.port.store(port, Ordering::Relaxed);
        // Discard completed as well as pending handshakes from the old sockets.
        // File and screen requests still complete against their original routes.
        self.admissions = JoinSet::new();
        self.pending = None;
        self.pairing = false;
        self.retries.clear();
        for (_, route) in self.peers.drain() {
            let _ = self.hub.send(HubCommand::RemovePeer {
                device_id: route.id,
            });
        }
        self.prune();
        self.logs
            .record("info", "network", format!("已重新监听 QUIC 端口 {port}"));
        self.announce_listener();
        self.snapshot();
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
        let clip_route = self.clipboard.as_ref().map(|o| &o.route);
        let clip_auto = self.clipboard.as_ref().is_some_and(|o| o.auto_sync);
        let clip_materialized = self.clipboard.as_ref().is_some_and(|o| o.materialized);
        let clip_bytes = self.clipboard.as_ref().map(|o| o.bytes);
        let clip_mimes = self.clipboard.as_ref().map(|o| &o.mimes);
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
            "remaining": self.space.pending_receipts().len(),
            "clipboard": clip,
            "clipboard_route": clip_route,
            "clipboard_auto": clip_auto,
            "clipboard_materialized": clip_materialized,
            "clipboard_bytes": clip_bytes,
            "clipboard_mimes": clip_mimes,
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
        self.admissions.spawn(async move {
            let result = admit(&local, &space, session).await;
            Job::Admission {
                manual,
                dial: None,
                dial_addr: None,
                result: Box::new(result),
            }
        });
    }

    fn dial(&mut self, addr: SocketAddr, expected: String, manual: bool) {
        let (node, local, space) = (self.node.clone(), self.local.clone(), self.space.clone());
        self.pairing |= manual;
        self.admissions.spawn(async move {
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
                dial_addr: Some(addr),
                result: Box::new(result),
            }
        });
    }

    fn complete(&mut self, job: Job) {
        match job {
            Job::Admission {
                manual,
                dial,
                dial_addr,
                result,
            } => {
                if manual {
                    self.pairing = false;
                }
                if let Some(fp) = dial
                    && let Some(retry) = self.retries.get_mut(&fp)
                {
                    if let Err(error) = &*result
                        && matches!(retry.failures, 0 | 4)
                    {
                        self.logs.record(
                            "warn",
                            "network",
                            format!("自动重连 {} 失败：{error}", retry.addr),
                        );
                    }
                    let delay = (1_u64 << retry.failures.min(5)).min(30);
                    retry.next = Some(Instant::now() + Duration::from_secs(delay));
                    retry.failures = retry.failures.saturating_add(1);
                }
                match *result {
                    Ok(session)
                        if self.space.allows(&session.peer_key()) && !session.is_closed() =>
                    {
                        if let Some(addr) = dial_addr {
                            let peer_fp = session.peer_key();
                            self.record_peer_addr(&peer_fp, addr);
                        }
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
        if let Some(next) = self.retry_listener {
            if Instant::now() < next {
                return;
            }
            self.renew_listener();
            if self.retry_listener.is_some() {
                return;
            }
        }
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
        self.prune_peer_addrs();
        self.prune();
        self.snapshot();
        self.tick();
    }

    fn record_peer_addr(&mut self, fp: &str, addr: SocketAddr) {
        if !self.space.allows(fp) {
            return;
        }
        let list = self.peer_addrs.entry(fp.to_owned()).or_default();
        if list.first() == Some(&addr) {
            return;
        }
        list.retain(|a| *a != addr);
        list.insert(0, addr);
        list.truncate(3);
        save_peer_addrs(&self.peer_addrs_path, &self.peer_addrs);
    }

    fn prune_peer_addrs(&mut self) {
        let before = self.peer_addrs.len();
        if self.space.joined() {
            self.peer_addrs.retain(|fp, _| self.space.allows(fp));
        } else {
            self.peer_addrs.clear();
        }
        if self.peer_addrs.len() != before {
            save_peer_addrs(&self.peer_addrs_path, &self.peer_addrs);
        }
    }

    fn prune(&mut self) {
        let online_route = |route: &str| self.peers.values().any(|r| r.key == route);
        self.offers.retain(|_, (offer, _)| online_route(&offer.route));
        self.clipboard = self.clipboard.take().filter(|c| online_route(&c.route));
        let snapshot: Vec<(DeviceId, u64, String)> = self
            .peers
            .iter()
            .filter(|(fp, _)| self.space.allows(fp))
            .map(|(fp, route)| (route.id.clone(), route.generation, fp.clone()))
            .collect();
        *self
            .live_targets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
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

    #[allow(clippy::too_many_lines)]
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
                let mimes = match &offer.kind {
                    PayloadKind::Clipboard { mime_types } => mime_types.clone(),
                    _ => Vec::new(),
                };
                let auto_sync = offer.total_bytes > 0
                    && offer.total_bytes <= DEFAULT_MOBILE_AUTO_CLIPBOARD_MAX_BYTES
                    && mimes.iter().any(|m| m == "text/plain");
                self.clipboard = Some(ClipboardOfferState {
                    route: route.key.clone(),
                    id: offer.id,
                    auto_sync,
                    materialized: false,
                    bytes: offer.total_bytes,
                    mimes,
                });
            }
            HubNotification::ClipboardMaterialized { offer_id, .. } => {
                if let Some(clip) = self.clipboard.as_mut()
                    && clip.id == offer_id
                {
                    clip.materialized = true;
                }
            }
            HubNotification::ClipboardInlineReceived {
                source,
                text,
                sensitive,
                label,
                materialized,
                ..
            } => {
                let Some(route) = self.peers.values().find(|r| r.id == source) else {
                    return;
                };
                let route_key = route.key.clone();
                // Inline delivery supersedes any earlier ordinary offer token.
                self.clipboard = None;
                (self.emit)(json!({
                    "type": "personal",
                    "event": "clipboard_inline",
                    "route": route_key,
                    "source": source,
                    "len": text.chars().count(),
                    "sensitive": sensitive,
                    "label": label,
                    "materialized": materialized,
                }));
            }
            HubNotification::ShelfParked(item) => {
                let Some(route) = self.peers.values().find(|r| r.id == item.offer.source) else {
                    return;
                };
                let PayloadKind::Files { entries } = item.offer.kind else {
                    return;
                };
                let Some(first) = entries.first() else { return };
                let remaining_paths: std::collections::HashSet<String> =
                    entries.iter().map(|e| e.relative_path.clone()).collect();
                let count = remaining_paths.len().max(1);
                self.next += 1;
                self.offers.insert(
                    self.next,
                    (
                        Offer {
                            route: route.key.clone(),
                            id: item.offer.id,
                        },
                        remaining_paths,
                    ),
                );
                (self.emit)(
                    json!({"type":"personal","event":"offer","token":self.next,"route":route.key,
                    "source":route.id,"name":first.relative_path,"bytes":item.offer.total_bytes,"count":count}),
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
                let mut remaining_count: Option<usize> = None;
                if let Some(token) = token
                    && let Some((_, remaining)) = self.offers.get_mut(&token)
                {
                    remaining.remove(&relative_path);
                    remaining_count = Some(remaining.len());
                    if remaining.is_empty() {
                        self.offers.remove(&token);
                    }
                }
                (self.emit)(
                    json!({"type":"personal","event":"file","token":token,"name":relative_path,
                    "path":saved_path,"bytes":bytes_transferred,"hash":blake3_hex,"remaining":remaining_count}),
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
            HubNotification::BulkReceiveFailed {
                source,
                conn_gen,
                payload_id,
                error,
            } => {
                if let Some(pid) = payload_id
                    && let Some(route) = self
                        .peers
                        .values()
                        .find(|p| p.id == source && p.generation == conn_gen)
                    && let Some((token, _)) = self
                        .offers
                        .iter()
                        .find(|(_, (o, _))| o.id == pid && o.route == route.key)
                {
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "bulk_failed",
                        "token": *token,
                        "route": route.key,
                        "message": error,
                    }));
                }
            }
            HubNotification::ShelfReceiveProgress {
                source,
                conn_gen,
                payload_id,
                bytes,
            } => {
                if let Some(route) = self
                    .peers
                    .values()
                    .find(|p| p.id == source && p.generation == conn_gen)
                    && let Some((token, _)) = self
                        .offers
                        .iter()
                        .find(|(_, (o, _))| o.id == payload_id && o.route == route.key)
                {
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "shelf_progress",
                        "token": *token,
                        "bytes": bytes,
                    }));
                }
                return;
            }
            HubNotification::Warning(e) => self.error(&e),
            _ => return,
        }
        self.snapshot();
    }

    #[allow(clippy::too_many_lines)]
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
                let mut known = Vec::new();
                for candidate in &peers {
                    if let Some(fp) = self.space.reconnect_candidate(&candidate.code) {
                        known.push((fp, candidate.addr));
                    }
                }
                for (fp, addr) in known {
                    self.record_peer_addr(&fp, addr);
                }
                self.nearby = peers;
                self.tick();
            }
            Request::Wake { background_ms } => self.wake(background_ms),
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
            Request::Remove { fingerprint } => {
                self.space.remove(&fingerprint)?;
                self.prune_peer_addrs();
            }
            Request::Leave => {
                self.space.leave()?;
                self.prune_peer_addrs();
            }
            Request::Retry => self.space.retry_save()?,
            Request::Permission {
                allow,
                file_read,
                file_write,
                command_exec,
                allowed_file_roots,
            } => {
                let policy = PermissionPolicy {
                    screenshot: allow,
                    input: allow && self.local.capabilities.input_inject,
                    clipboard: false,
                    file_read,
                    file_write,
                    command_exec,
                    allowed_file_roots,
                };
                self.hub.send(HubCommand::SetPermissionPolicy { policy })?;
            }
            Request::Publish { sequence } => {
                self.clipboard = None;
                match sequence {
                    Some(seq) => self
                        .hub
                        .send(HubCommand::PublishLocalClipboardIfSequence { sequence: seq })?,
                    None => self.hub.send(HubCommand::PublishLocalClipboardNow)?,
                }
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
                let res = (|| -> Result<()> {
                    let (offer, _) = self.offers.get(&token).ok_or("文件已接收或来源已离线")?;
                    let route = self.route(&offer.route)?;
                    self.hub
                        .client()
                        .for_connection(route.id.clone(), route.generation)
                        .send(HubCommand::TakeShelfItem {
                            from: Some(route.id.clone()),
                            payload_id: offer.id,
                        })
                })();
                if let Err(err) = res {
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "error",
                        "token": token,
                        "message": err,
                    }));
                }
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

fn load_peer_addrs(path: &Path) -> HashMap<String, Vec<SocketAddr>> {
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_peer_addrs(path: &Path, addrs: &HashMap<String, Vec<SocketAddr>>) {
    let Ok(bytes) = serde_json::to_vec(addrs) else {
        return;
    };
    let _ = write_atomic(path, &bytes);
}

/// Ephemeral one-shot QUIC OTP pusher reusing an existing live `PersonalSpace` instance so
/// in-memory revocations, blocked states, and roster mutations are never bypassed or overwritten.
#[allow(clippy::too_many_arguments)]
pub async fn push_otp_oneshot_with_space<S: std::hash::BuildHasher>(
    identity: NodeIdentity,
    space: PersonalSpace,
    local: DeviceInfo,
    code: String,
    sender: Option<String>,
    extra_nearby: Vec<(String, SocketAddr)>,
    exclude_fps: HashSet<String, S>,
    overall_timeout: Duration,
) -> Result<OtpDeliveryReport> {
    if code.is_empty() || code.len() > MAX_INLINE_CLIPBOARD_BYTES {
        return Err("验证码长度无效".into());
    }
    if !space.joined() || space.is_blocked() {
        return Ok(OtpDeliveryReport::default());
    }

    let excluded: HashSet<String> = exclude_fps
        .into_iter()
        .map(|fp| fp.to_ascii_lowercase())
        .collect();
    let addr_cache_path = space.path().with_file_name("personal-peer-addrs-v1.json");
    let mut cached = load_peer_addrs(&addr_cache_path);
    let mut cache_dirty = false;

    for (short_code, addr) in extra_nearby {
        if let Some(fp) = space.reconnect_candidate(&short_code)
            && space.allows(&fp)
        {
            let list = cached.entry(fp).or_default();
            if list.first() != Some(&addr) {
                list.retain(|a| *a != addr);
                list.insert(0, addr);
                list.truncate(3);
                cache_dirty = true;
            }
        }
    }
    if cache_dirty {
        save_peer_addrs(&addr_cache_path, &cached);
    }

    let targets: Vec<(String, Vec<SocketAddr>)> = cached
        .into_iter()
        .filter(|(fp, addrs)| {
            space.allows(fp)
                && !excluded.contains(&fp.to_ascii_lowercase())
                && !addrs.is_empty()
        })
        .collect();

    let mut confirmed_fps = Vec::new();
    if !targets.is_empty() {
        let (node, _) = listen(&local, &identity)?;
        let deadline = Instant::now() + overall_timeout;
        let mut tasks = JoinSet::new();
        for (fp, addrs) in targets {
            let node = node.clone();
            let local = local.clone();
            let space = space.clone();
            let code = code.clone();
            let sender = sender.clone();
            tasks.spawn(async move {
                deliver_otp_to_member(node, local, space, fp, addrs, code, sender, deadline).await
            });
        }

        while let Ok(Some(res)) = timeout(
            deadline.saturating_duration_since(Instant::now()),
            tasks.join_next(),
        )
        .await
        {
            if let Ok(Some(fp)) = res {
                confirmed_fps.push(fp.to_ascii_lowercase());
            }
        }
        tasks.abort_all();
        node.close("otp oneshot done");
    }

    let confirmed_set: HashSet<&str> = confirmed_fps.iter().map(String::as_str).collect();
    let remaining_eligible = space
        .devices()
        .into_iter()
        .filter(|m| {
            let fp = m.fingerprint.to_ascii_lowercase();
            !m.paused && !excluded.contains(&fp) && !confirmed_set.contains(fp.as_str())
        })
        .count();
    Ok(OtpDeliveryReport {
        confirmed_fps,
        remaining_eligible,
    })
}

/// Cold-start variant of [`push_otp_oneshot_with_space`] that opens the persisted identity and
/// roster when no live `MobileSpace` engine is running in this process.
pub async fn push_otp_oneshot_detailed<S: std::hash::BuildHasher>(
    identity_path: &Path,
    local: DeviceInfo,
    code: String,
    sender: Option<String>,
    extra_nearby: Vec<(String, SocketAddr)>,
    exclude_fps: HashSet<String, S>,
    overall_timeout: Duration,
) -> Result<OtpDeliveryReport> {
    if code.is_empty() || code.len() > MAX_INLINE_CLIPBOARD_BYTES {
        return Err("验证码长度无效".into());
    }
    let roster_path = identity_path.with_file_name("personal-space-v1.json");
    if !roster_path.try_exists().map_err(|e| e.to_string())? {
        return Ok(OtpDeliveryReport::default());
    }
    let identity = NodeIdentity::load_from_file(identity_path).map_err(|e| e.to_string())?;
    let space = PersonalSpace::open(roster_path, identity.clone())?;
    push_otp_oneshot_with_space(
        identity,
        space,
        local,
        code,
        sender,
        extra_nearby,
        exclude_fps,
        overall_timeout,
    )
    .await
}

/// Ephemeral one-shot QUIC OTP pusher used when a mobile app wakes briefly in the background
/// (such as an iOS 17+ Shortcuts `AppIntent` automation) and has no live long-lived connections.
///
/// Reuses the device's existing signed `PersonalSpace` identity and mTLS admission; never creates
/// a new identity, never sends to non-personal or paused devices, and never queues offline OTPs.
pub async fn push_otp_oneshot(
    identity_path: &Path,
    local: DeviceInfo,
    code: String,
    sender: Option<String>,
    extra_nearby: Vec<(String, SocketAddr)>,
    overall_timeout: Duration,
) -> Result<usize> {
    Ok(push_otp_oneshot_detailed(
        identity_path,
        local,
        code,
        sender,
        extra_nearby,
        HashSet::new(),
        overall_timeout,
    )
    .await?
    .confirmed_fps
    .len())
}

#[allow(clippy::too_many_arguments)]
async fn deliver_otp_to_member(
    node: QuicNode,
    local: DeviceInfo,
    space: PersonalSpace,
    expected_fp: String,
    addrs: Vec<SocketAddr>,
    code: String,
    sender: Option<String>,
    deadline: Instant,
) -> Option<String> {
    for addr in addrs.into_iter().take(3) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_millis(200) {
            return None;
        }
        let dial_budget = remaining.min(Duration::from_secs(2));
        let Ok(Ok(session)) = timeout(
            dial_budget,
            node.connect_personal(addr, PersonalLink::Resume),
        )
        .await
        else {
            continue;
        };
        if !session
            .remote_fingerprint()
            .full_hex()
            .eq_ignore_ascii_case(&expected_fp)
            || session.personal_link() != Some(PersonalLink::Resume)
        {
            session.close("identity mismatch");
            continue;
        }
        let Ok(Ok(session)) = timeout(
            deadline.saturating_duration_since(Instant::now()),
            admit(&local, &space, session),
        )
        .await
        else {
            continue;
        };
        let delivered =
            send_otp_on_session(&session, &local, &code, sender.as_deref(), deadline).await;
        session.close("otp oneshot done");
        return delivered.then_some(expected_fp);
    }
    None
}

async fn send_otp_on_session(
    session: &PeerSession,
    local: &DeviceInfo,
    code: &str,
    sender: Option<&str>,
    deadline: Instant,
) -> bool {
    let supports_inline = negotiate_inline_clipboard(session, deadline).await;
    let generation = now_ms().max(1);
    let offer_id = PayloadId(generation);
    if supports_inline {
        send_otp_inline(session, local, offer_id, generation, code, sender, deadline).await
    } else {
        send_otp_legacy(session, local, offer_id, generation, code, deadline).await
    }
}

async fn negotiate_inline_clipboard(session: &PeerSession, deadline: Instant) -> bool {
    let _ = session
        .send_control(&ControlMessage::TableSyncRequest {
            circle_id: CLIPBOARD_INLINE_CAP_PROBE.to_owned(),
        })
        .await;

    let probe_deadline = (Instant::now() + Duration::from_millis(800)).min(deadline);
    while Instant::now() < probe_deadline {
        let rem = probe_deadline.saturating_duration_since(Instant::now());
        match timeout(rem, session.recv_control()).await {
            Ok(Ok(Some(ControlMessage::TableSyncRequest { circle_id })))
                if circle_id == CLIPBOARD_INLINE_CAP_PROBE =>
            {
                return true;
            }
            Ok(Ok(Some(ControlMessage::Heartbeat { sent_at_ms }))) => {
                let _ = session
                    .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                    .await;
            }
            Ok(Ok(Some(_))) => {}
            _ => break,
        }
    }
    false
}

async fn send_otp_inline(
    session: &PeerSession,
    local: &DeviceInfo,
    offer_id: PayloadId,
    generation: u64,
    code: &str,
    sender: Option<&str>,
    deadline: Instant,
) -> bool {
    let inline = InlineClipboard {
        id: offer_id,
        source: local.id.clone(),
        generation,
        text: code.to_owned(),
        sensitive: true,
        label: sender
            .map(|s| s.trim().chars().take(48).collect::<String>())
            .filter(|s| !s.is_empty()),
    };
    if session
        .send_control(&ControlMessage::ClipboardInline(Box::new(inline)))
        .await
        .is_err()
    {
        return false;
    }
    // Wait for explicit application-level inline clipboard ACK correlated to `offer_id`
    // so stale-generation rejections or dropped streams cannot falsely confirm delivery.
    let expected_accept = format!("{CLIPBOARD_INLINE_ACK_PREFIX}{}:1", offer_id.0);
    let expected_reject = format!("{CLIPBOARD_INLINE_ACK_PREFIX}{}:0", offer_id.0);
    let ack_deadline = (Instant::now() + Duration::from_millis(1500)).min(deadline);
    while Instant::now() < ack_deadline {
        let rem = ack_deadline.saturating_duration_since(Instant::now());
        match timeout(rem, session.recv_control()).await {
            Ok(Ok(Some(ControlMessage::TableSyncRequest { circle_id })))
                if circle_id == expected_accept =>
            {
                return true;
            }
            Ok(Ok(Some(ControlMessage::TableSyncRequest { circle_id })))
                if circle_id == expected_reject =>
            {
                return false;
            }
            Ok(Ok(Some(ControlMessage::Heartbeat { sent_at_ms }))) => {
                let _ = session
                    .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                    .await;
            }
            Ok(Ok(Some(_))) => {}
            _ => return false,
        }
    }
    false
}

async fn send_otp_legacy(
    session: &PeerSession,
    local: &DeviceInfo,
    offer_id: PayloadId,
    generation: u64,
    code: &str,
    deadline: Instant,
) -> bool {
    let offer = PayloadOffer {
        id: offer_id,
        source: local.id.clone(),
        generation,
        kind: PayloadKind::Clipboard {
            mime_types: vec!["text/plain".to_owned()],
        },
        total_bytes: code.len() as u64,
        lazy: true,
    };
    if session
        .send_control(&ControlMessage::ClipboardOffer(offer))
        .await
        .is_err()
    {
        return false;
    }
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match timeout(rem, session.recv_control()).await {
            Ok(Ok(Some(ControlMessage::ClipboardFetchRequest {
                offer_id: req_id,
                mime_type,
            }))) if req_id == offer_id && mime_type == "text/plain" => {
                let send_rem = deadline.saturating_duration_since(Instant::now());
                if send_rem.is_zero() {
                    return false;
                }
                return matches!(
                    timeout(
                        send_rem,
                        session.send_clipboard_bulk_confirmed(req_id, mime_type, code.as_bytes()),
                    )
                    .await,
                    Ok(Ok(_))
                );
            }
            Ok(Ok(Some(ControlMessage::Heartbeat { sent_at_ms }))) => {
                let _ = session
                    .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                    .await;
            }
            Ok(Ok(Some(_))) => {}
            _ => break,
        }
    }
    false
}

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "tests move files to provoke save failures")]
mod tests;
