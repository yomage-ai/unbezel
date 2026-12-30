//! A local replica of shared tables. Only signed records travel between
//! replicas. The original file and the user's downloaded copies stay separate.
mod files;
mod link;
mod log;

use super::{
    PersonalSpace, Result,
    roster::{Device, encode, sign},
};
use log::{Board, Change, Records, Signed, nonce, now};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
};
use tokio::sync::{oneshot, watch};
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_proto::DeviceInfo;
use unbezel_transport::{PeerSession, QuicNode, storage::write_atomic_with};

type Replica = BTreeMap<String, Arc<Board>>;
type Emit = Arc<dyn Fn(Value) + Send + Sync>;

#[derive(Serialize, Deserialize)]
struct Stored {
    owner: String,
    tables: BTreeMap<String, Records>,
    #[serde(default)]
    personal: std::collections::BTreeSet<String>,
}

#[derive(Clone)]
pub struct Tables(Arc<Inner>);

impl std::fmt::Debug for Tables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tables")
            .field("count", &self.0.db.borrow().len())
            .finish_non_exhaustive()
    }
}

struct Inner {
    space: PersonalSpace,
    load_error: Option<String>,
    local: Device,
    dir: PathBuf,
    inbox: OrderedMutex<PathBuf>,
    emit: Emit,
    db: watch::Sender<Arc<Replica>>,
    writer: OrderedMutex<()>,
    rendering: OrderedMutex<()>,
    peers: OrderedMutex<HashMap<String, Arc<PeerSession>>>,
    pending: OrderedMutex<Option<(String, oneshot::Sender<bool>)>>,
    routes: OrderedMutex<link::Routes>,
    connected: tokio::sync::Notify,
    downloads: OrderedMutex<HashSet<String>>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Command {
    Refresh,
    Create {
        name: String,
        expires: Option<u64>,
    },
    Invite {
        circle: String,
        code: String,
        addr: SocketAddr,
    },
    Respond {
        token: String,
        accept: bool,
    },
    Leave {
        circle: String,
        party: String,
    },
    Recall {
        circle: String,
        key: String,
    },
    Layout {
        circle: String,
        key: String,
        position: [f32; 2],
    },
    Arrange {
        circle: String,
    },
    Post {
        circle: String,
        #[serde(flatten)]
        post: files::Post,
    },
    Take {
        circle: String,
        key: String,
    },
}

impl Tables {
    pub fn open(space: PersonalSpace, info: &DeviceInfo, inbox: PathBuf, emit: Emit) -> Self {
        let dir = space.path.with_file_name("personal-tea-v1");
        let (replica, load_error) = match Self::load(&space, &dir) {
            Ok(db) => (db, None),
            Err(error) => (
                Replica::new(),
                Some(format!("无法读取本机茶几，原目录已保留。{error}")),
            ),
        };
        let mut local = Device::local(&space.identity, info);
        local.name.clone_from(&info.name);
        let tables = Self(Arc::new(Inner {
            space,
            load_error,
            local,
            dir,
            inbox: OrderedMutex::new(inbox, LockRank::TABLE_LEAF, "Tables::inbox"),
            emit,
            db: watch::channel(Arc::new(replica)).0,
            writer: OrderedMutex::new((), LockRank::TABLE_WRITER, "Tables::writer"),
            rendering: OrderedMutex::new((), LockRank::TABLE_RENDERING, "Tables::rendering"),
            peers: OrderedMutex::new(HashMap::new(), LockRank::TABLE_PEERS, "Tables::peers"),
            pending: OrderedMutex::new(None, LockRank::TABLE_LEAF, "Tables::pending"),
            routes: OrderedMutex::new(
                link::Routes::default(),
                LockRank::TABLE_ROUTES,
                "Tables::routes",
            ),
            connected: tokio::sync::Notify::new(),
            downloads: OrderedMutex::new(HashSet::new(), LockRank::TABLE_LEAF, "Tables::downloads"),
        }));
        tables.reconcile();
        tables
    }

    fn load(space: &PersonalSpace, dir: &std::path::Path) -> Result<Replica> {
        std::fs::create_dir_all(dir.join("originals")).map_err(|e| e.to_string())?;
        let path = dir.join("catalog.json");
        let mut replica = Replica::new();
        if path.try_exists().map_err(|e| e.to_string())? {
            let saved: Stored =
                serde_json::from_reader(std::fs::File::open(path).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            if saved.owner != space.owner {
                return Err("茶几目录与此设备不匹配".into());
            }
            for (id, records) in saved.tables {
                let mut board = Board {
                    personal: saved.personal.contains(&id),
                    ..Board::default()
                };
                board.merge(&id, records, &space.owner)?;
                replica.insert(id, Arc::new(board));
            }
        }
        Ok(replica)
    }

    fn me(&self) -> &str {
        &self.0.space.owner
    }
    fn event(&self, payload: &Value) {
        (self.0.emit)(payload.clone());
    }
    fn message(&self, message: &str) {
        self.event(&json!({"event":"message","message":message}));
    }

    pub fn set_inbox(&self, path: PathBuf) {
        *self.0.inbox.lock().unwrap() = path;
    }

    /// For the transport's table-only admission list. A full fingerprint
    /// and current signed grant are still checked on every operation.
    pub fn authorized_peers(&self) -> HashSet<unbezel_transport::PeerFingerprint> {
        let db = self.0.db.borrow().clone();
        db.values()
            .filter(|b| b.live(self.me()))
            .flat_map(|b| b.active.keys())
            .filter(|fp| fp.as_str() != self.me() && !self.0.space.has_seen(fp))
            .filter_map(|fp| unbezel_transport::PeerFingerprint::from_hex(fp))
            .collect()
    }

    pub fn available(&self, circle: &str) -> bool {
        self.board(circle).is_ok()
    }

    pub fn snapshot(&self) {
        if let Some(error) = &self.0.load_error {
            self.message(error);
            return;
        }
        let _guard = self.0.rendering.lock().unwrap();
        let db = self.0.db.borrow().clone();
        let peers = self.0.peers.lock().unwrap();
        let routes = self.0.routes.lock().unwrap();
        let mut circles = vec![];
        let mut members = vec![];
        let mut details = BTreeMap::new();
        let mut cards = vec![];
        for (id, b) in db.iter().filter(|(_, b)| b.live(self.me())) {
            circles.push([id, &b.name]);
            let codes: Vec<_> = b
                .active
                .keys()
                .filter_map(|fp| {
                    unbezel_transport::PeerFingerprint::from_hex(fp).map(|f| f.short_code())
                })
                .collect();
            details.insert(
                id,
                json!({"expires":b.expires,"party":b.party(self.me()),"codes":codes}),
            );
            for (party, label) in &b.parties {
                members.push(json!({"id":party,"label":label,"circle":id,"mine":b.party(self.me())==Some(party)}));
            }
            let slots = b.slots();
            for (key, (source, author, c)) in &b.cards {
                let mine = source == self.me();
                let online = mine
                    || peers.get(source).is_some_and(|s| !s.is_closed())
                    || (b.live(source) && routes.parked.contains_key(source));
                let place = b.layout.get(key);
                let files: Vec<_> = c.files.iter().map(|(name, _)| name).collect();
                cards.push(json!({
                    "key": key, "circle": id, "owner": author.name, "mine": mine,
                    "online": online, "name": c.name, "text": c.text, "size": c.size,
                    "count": files.len().max(1), "files": files, "note": c.note,
                    "slot": slots[key.as_str()], "time": c.time, "preview": c.preview,
                    "position": place.map(|v| v.2), "revision": place.map(|v| v.0),
                }));
            }
        }
        drop(routes);
        drop(peers);
        cards.sort_by_key(|c| std::cmp::Reverse(c["time"].as_u64()));
        self.event(&json!({"event":"catalog","gateway":true,"details":details,"circles":circles,"members":members,"cards":cards}));
    }

    fn edit(&self, change: impl FnOnce(&mut Replica) -> Result<bool>) -> Result<()> {
        if let Some(error) = &self.0.load_error {
            return Err(error.clone());
        }
        let guard = self.0.writer.lock().unwrap();
        let old = self.0.db.borrow().clone();
        let mut next = (*old).clone();
        if !change(&mut next)? {
            return Ok(());
        }
        let stored = Stored {
            owner: self.me().into(),
            personal: next
                .iter()
                .filter(|(_, b)| b.personal)
                .map(|(id, _)| id.clone())
                .collect(),
            tables: next
                .iter()
                .map(|(id, b)| (id.clone(), b.records.clone()))
                .collect(),
        };
        write_atomic_with(&self.0.dir.join("catalog.json"), |out| {
            Ok(serde_json::to_writer(out, &stored)?)
        })
        .map_err(|e| e.to_string())?;
        for (circle, b) in old.iter() {
            for (key, (fp, _, c)) in &b.cards {
                if fp == self.me()
                    && c.hash.is_some()
                    && !next.get(circle).is_some_and(|n| n.cards.contains_key(key))
                {
                    let _ = std::fs::remove_file(self.original(key));
                }
            }
        }
        let mut routes = self.0.routes.lock().unwrap();
        for (id, b) in &next {
            if let Some(previous) = old.get(id)
                && !Arc::ptr_eq(previous, b)
            {
                // Include previous members so a sleeping peer gets its removal.
                for fp in previous.active.keys() {
                    routes.wake(fp, id);
                }
            }
        }
        self.0.db.send_replace(Arc::new(next));
        drop(routes);
        drop(guard);
        self.snapshot();
        Ok(())
    }

    fn board(&self, circle: &str) -> Result<Arc<Board>> {
        self.0
            .db
            .borrow()
            .get(circle)
            .filter(|b| b.live(self.me()))
            .cloned()
            .ok_or_else(|| "茶几已不可用".into())
    }

    fn issue(&self, circle: &str, b: &Board, change: Change) -> Result<(String, Signed)> {
        let parent = if circle.is_empty() {
            ""
        } else {
            b.active.get(self.me()).ok_or("没有茶几访问权")?
        };
        Signed::issue(
            &self.0.local,
            &self.0.space.identity,
            circle,
            parent,
            change,
        )
    }

    fn append(&self, circle: &str, change: Change) -> Result<()> {
        self.edit(|db| {
            let board = db
                .get_mut(circle)
                .filter(|b| b.live(self.me()))
                .ok_or("茶几已不可用")?;
            let (key, r) = self.issue(circle, board, change)?;
            Arc::make_mut(board).merge(circle, Records::from([(key, r)]), self.me())
        })
    }

    // Only a confirmed personal relationship can extend an existing party.
    // A pause is local and does not revoke that device on everyone else's copy.
    fn update_members(&self, db: &mut Replica) -> Result<bool> {
        let space = &self.0.space;
        if space.is_blocked() {
            return Ok(false);
        }
        let state = space.state.borrow().clone();
        let mut changed = false;
        for (circle, board) in db.iter_mut() {
            if !board.live(self.me()) {
                continue;
            }
            if state.active(self.me()) && !board.personal {
                Arc::make_mut(board).personal = true;
                changed = true;
            }
            // Leaving that space invalidates its tables, but the phone may
            // still create or accept a new table as a standalone device.
            if !board.personal {
                continue;
            }
            let mut updates = Records::new();
            for fp in &state.roster.identities {
                if state.active(fp)
                    && state.active(self.me())
                    && !board.knows(fp)
                    && state.allows(fp)
                {
                    let (id, r) = self.issue(circle, board, Change::Extend { fp: fp.clone() })?;
                    updates.insert(id, r);
                } else if (fp == self.me() || state.active(self.me()))
                    && !state.active(fp)
                    && board.live(fp)
                    && board.party(fp) == board.party(self.me())
                {
                    let (id, r) = self.issue(circle, board, board.block(fp))?;
                    updates.insert(id, r);
                }
            }
            if !updates.is_empty() {
                changed |= Arc::make_mut(board).merge(circle, updates, self.me())?;
            }
        }
        Ok(changed)
    }

    pub fn reconcile(&self) {
        if self.0.load_error.is_some() {
            return;
        }
        if let Err(error) = self.edit(|db| self.update_members(db)) {
            self.message(&error);
        }
    }

    pub fn command(&self, request: Value, node: Option<QuicNode>) {
        let this = self.clone();
        tokio::spawn(async move {
            let invitation = (request["action"] == "invite").then(|| request["code"].clone());
            let circle = request
                .get("circle")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_owned);
            if let Err(error) = this.handle(request, node).await {
                this.event(
                    &json!({"event":"message","message":error,"circle":circle,"error":true}),
                );
            }
            if let Some(code) = invitation {
                this.event(&json!({"event":"invite_finished","circle":circle,"code":code}));
            }
        });
    }

    fn arrange(&self, circle: &str) -> Result<()> {
        self.edit(|db| {
            let board = db
                .get_mut(circle)
                .filter(|b| b.live(self.me()))
                .ok_or("茶几已不可用")?;
            let mut keys: Vec<_> = board.cards.iter().collect();
            keys.sort_by_key(|(key, (_, _, c))| (c.time, *key));
            let mut records = Records::new();
            let mut revision = board.next_revision();
            for (index, (key, _)) in keys.into_iter().enumerate() {
                let position = [(index % 3) as f32 / 2.0, (index / 3) as f32 * 174.0 / 256.0];
                let (id, r) = self.issue(
                    circle,
                    board,
                    Change::Layout {
                        key: key.clone(),
                        position,
                        revision,
                    },
                )?;
                records.insert(id, r);
                revision = revision.saturating_add(1);
            }
            Arc::make_mut(board).merge(circle, records, self.me())
        })
    }

    async fn handle(&self, request: Value, node: Option<QuicNode>) -> Result<()> {
        match serde_json::from_value(request).map_err(|e| e.to_string())? {
            Command::Refresh => self.refresh(None),
            Command::Create { name, expires } => {
                let name = name.trim().to_owned();
                if expires.is_some_and(|t| t <= now()) {
                    return Err("茶几已过期".into());
                }
                let mut board = Board::default();
                let (id, r) = self.issue(
                    "",
                    &board,
                    Change::Create {
                        name,
                        expires,
                        nonce: nonce()?,
                    },
                )?;
                board.merge(&id, Records::from([(id.clone(), r)]), self.me())?;
                self.edit(|db| {
                    db.insert(id.clone(), Arc::new(board));
                    self.update_members(db)?;
                    Ok(true)
                })?;
                self.event(&json!({"event":"created","circle":id}));
            }
            Command::Invite { circle, code, addr } => {
                self.invite(node.ok_or("无法连接附近设备")?, circle, code, addr)
                    .await?;
            }
            Command::Respond { token, accept } => {
                let mut pending = self.0.pending.lock().unwrap();
                let (_, reply) = pending.take_if(|(t, _)| *t == token).ok_or("邀请已失效")?;
                reply.send(accept).map_err(|_| "邀请已失效")?;
            }
            Command::Leave { circle, party } => {
                let b = self.board(&circle)?;
                if !b.parties.contains_key(&party) {
                    return Err("成员已离开".into());
                }
                self.append(&circle, Change::Leave { party })?;
            }
            Command::Recall { circle, key } => {
                if self
                    .board(&circle)?
                    .cards
                    .get(&key)
                    .is_none_or(|(fp, _, _)| fp != self.me())
                {
                    return Err("只能撤回本机发布的内容".into());
                }
                self.append(&circle, Change::Recall { key })?;
            }
            Command::Layout {
                circle,
                key,
                position,
            } => {
                let b = self.board(&circle)?;
                if !b.cards.contains_key(&key) {
                    return Err("卡片已撤回".into());
                }
                let revision = b.next_revision();
                self.append(
                    &circle,
                    Change::Layout {
                        key,
                        revision,
                        position,
                    },
                )?;
            }
            Command::Arrange { circle } => self.arrange(&circle)?,
            Command::Post { circle, post } => self.publish_card(circle, post).await?,
            Command::Take { circle, key } => self.take(circle, key).await,
        }
        Ok(())
    }
}
