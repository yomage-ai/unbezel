//! Adapter between the signed table replica and the existing CPUI board.
//! Signed IDs never enter v3 grants, discovery metadata, or the legacy hub.
use super::{
    BackendState, InternalEvent, PendingCircleInviteDto, ShelfLandingDto, UiPushEvent,
    collect_preview_image_paths, decode_png_to_rgba, format_bytes, load_thumbnail_rgba,
    now_epoch_ms,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use unbezel_proto::{CirclePreset, DeviceInfo};
use unbezel_runtime::personal::{PersonalSpace, table::Tables};

const PREFIX: &str = "tea:";
pub(super) fn raw(id: &str) -> Option<&str> {
    id.strip_prefix(PREFIX)
}
fn tagged(id: &str) -> String {
    format!("{PREFIX}{id}")
}

pub(super) struct Tea {
    pub engine: Tables,
    circles: Vec<Value>,
    cards: Vec<Value>,
    positions: HashMap<String, Value>,
    pub(super) invitation: Option<PendingCircleInviteDto>,
    outgoing: HashMap<(String, String), Value>,
    finished: HashMap<String, Instant>,
    initialized: bool,
}

impl Tea {
    pub(super) fn open(
        space: PersonalSpace,
        local: &DeviceInfo,
        inbox: PathBuf,
        tx: mpsc::UnboundedSender<InternalEvent>,
    ) -> Self {
        let engine = Tables::open(
            space,
            local,
            inbox,
            Arc::new(move |event| {
                let _ = tx.send(InternalEvent::Tea(event));
            }),
        );
        Self {
            engine,
            circles: vec![],
            cards: vec![],
            positions: HashMap::new(),
            invitation: None,
            outgoing: HashMap::new(),
            finished: HashMap::new(),
            initialized: false,
        }
    }

    pub(super) fn request(&self, body: Value) {
        self.engine.command(body, None);
    }

    // Only pass the effective edge to the input hub. Signed table IDs stay here.
    pub(super) fn drawer_edge(&self, config: &super::AppConfig) -> Option<unbezel_proto::Edge> {
        crate::table_drawer::automatic_edge(
            config.table_drawer_mode,
            &config.table_drawer_edge,
            !self.circles.is_empty(),
        )
    }

    pub(super) fn add_to(&self, snapshot: &mut Value) {
        if let Some(circles) = snapshot["circles"].as_array_mut() {
            circles.extend_from_slice(&self.circles);
        }
        if let Some(cards) = snapshot["shared_table_items"].as_array_mut() {
            cards.extend_from_slice(&self.cards);
        }
        if let Some(positions) = snapshot["table_item_positions"].as_object_mut() {
            for (key, pos) in &self.positions {
                positions.insert(key.clone(), pos.clone());
            }
        }
        if let Some(pending) = snapshot["pending_circle_invites"].as_array_mut()
            && let Some(inv) = &self.invitation
        {
            pending.push(json!(inv));
        }
        if let Some(outgoing) = snapshot["pending_outbound_circle_invites"].as_array_mut() {
            outgoing.extend(self.outgoing.values().cloned());
        }
    }

    pub(super) fn party(&self, circle: &str) -> Option<&str> {
        self.circles.iter().find(|c| c["circle_id"] == circle)?["party"].as_str()
    }

    // The full signed post ID remains attached to every command. The short
    // numeric handle is used only by the old canvas API.
    pub(super) fn card(
        &self,
        circle: &str,
        from: &str,
        id: u64,
        time: Option<u64>,
    ) -> Option<&str> {
        self.cards.iter().find(|c| {
            c["source"] == from
                && c["circle_id"] == circle
                && c["id"] == id
                && time.is_none_or(|t| c["created_at_ms"] == t)
        })?["key"]
            .as_str()
    }

    pub(super) fn move_card(&self, key: &str, x: f32, y: f32) -> bool {
        let Some((source, _)) = key.rsplit_once(':') else {
            return false;
        };
        let Some(card) = self
            .cards
            .iter()
            .find(|c| c["source"] == source && storage_key(c) == key)
        else {
            return false;
        };
        if x.is_finite() && y.is_finite() {
            self.request(
                json!({"action":"layout","circle":card["circle"],"key":card["key"],
                "position":[x.clamp(0.,1.),y.clamp(0.,256.)]}),
            );
        }
        true
    }

    pub(super) fn publish_files(
        &self,
        circle: &str,
        paths: Vec<PathBuf>,
        note: Option<String>,
        pos: Option<[f32; 2]>,
    ) {
        let engine = self.engine.clone();
        let id = circle.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut request =
                json!({"action":"post","circle":id,"paths":paths,"note":note,"position":pos});
            if let Some(path) = collect_preview_image_paths(&paths, 1).first()
                && let Some((w, h, pixels)) = load_thumbnail_rgba(path, 176)
            {
                request["width"] = json!(w);
                request["height"] = json!(h);
                request["rgba"] = json!(STANDARD.encode(pixels));
            }
            engine.command(request, None);
        });
    }

    fn update_catalog(
        &mut self,
        event: &Value,
        config: &super::AppConfig,
        hub: Option<&super::DeskHubClient>,
    ) -> Vec<String> {
        let previous = self.drawer_edge(config);
        let added = self.catalog(event);
        let edge = self.drawer_edge(config);
        if edge != previous && let Some(hub) = hub {
            let _ = hub.set_table_drawer_edge(edge);
        }
        added
    }

    fn catalog(&mut self, event: &Value) -> Vec<String> {
        let list = |name: &str| event[name].as_array().map_or(&[][..], Vec::as_slice);
        self.circles = list("circles")
            .iter()
            .filter_map(|pair| {
                let id = pair[0].as_str()?;
                let details = &event["details"][id];
                let parties: Vec<_> = list("members")
                    .iter()
                    .filter(|p| p["circle"] == id && p["mine"] == false)
                    .collect();
                let preset = if details["expires"].is_number() {
                    CirclePreset::Guest
                } else {
                    CirclePreset::Home
                };
                Some(json!({
                    "circle_id": tagged(id), "name": pair[1], "party": details["party"],
                    "table_codes": details["codes"], "parties": parties,
                    "expires_at_ms": details["expires"], "preset": preset,
                }))
            })
            .collect();
        let mut previous: HashMap<_, _> = self
            .cards
            .drain(..)
            .map(|card| (card["key"].as_str().unwrap_or_default().to_owned(), card))
            .collect();
        self.positions.clear();
        let mut added = vec![];
        for c in list("cards") {
            let (Some(key), Some(circle)) = (c["key"].as_str(), c["circle"].as_str()) else {
                continue;
            };
            let mut card = if let Some(old) = previous.remove(key) {
                old
            } else {
                added.push(key.to_owned());
                new_card(c, circle, key)
            };
            card["slot"] = c["slot"].clone();
            card["source_online"] = c["online"].clone();
            card["revision"] = json!(c["revision"].as_u64().unwrap_or_default());
            if c["position"].is_array() {
                self.positions
                    .insert(storage_key(&card), c["position"].clone());
            }
            self.cards.push(card);
        }
        added
    }

    fn transfer(&mut self, event: &Value) {
        let Some(card) = self.cards.iter_mut().find(|c| c["key"] == event["key"]) else {
            return;
        };
        let status = event["event"].as_str().unwrap_or_default();
        let key = event["key"].as_str().unwrap_or_default();
        if status == "progress" {
            self.finished.remove(key);
        } else {
            self.finished.insert(key.to_owned(), Instant::now());
        }
        let mut fraction = event["fraction"].as_f64().unwrap_or_default();
        let label = match status {
            "progress" if fraction >= 1. => "正在校验".to_owned(),
            "progress" => format!(
                "{}% · {}/s",
                (fraction * 100.) as u64,
                format_bytes(event["rate"].as_u64().unwrap_or_default())
            ),
            "saved" => {
                card["local_paths"] = event["paths"].clone();
                fraction = 1.;
                "已拿取".to_owned()
            }
            "drop_finished" if event["ok"] == true => {
                fraction = 1.;
                "文件已就绪".to_owned()
            }
            _ => "接收失败，点击重试".to_owned(),
        };
        card["transfer_fraction"] = json!(fraction);
        card["transfer_label"] = json!(label);
    }

    pub(super) fn clear_transfer_labels(&mut self, now: Instant) -> bool {
        let mut changed = false;
        self.finished.retain(|key, end| {
            if now.duration_since(*end) < Duration::from_secs(6) {
                return true;
            }
            if let Some(card) = self.cards.iter_mut().find(|c| c["key"] == key.as_str()) {
                card["transfer_label"] = Value::Null;
                changed = true;
            }
            false
        });
        changed
    }
}

fn storage_key(card: &Value) -> String {
    format!(
        "{}:{}",
        card["source"].as_str().unwrap_or_default(),
        card["id"]
    )
}

fn new_card(c: &Value, circle: &str, key: &str) -> Value {
    let text = c["text"].as_str().unwrap_or_default();
    let is_text = !text.is_empty();
    let files = if is_text {
        json!([])
    } else if c["files"].as_array().is_some_and(|f| !f.is_empty()) {
        c["files"].clone()
    } else {
        json!([c["name"]])
    };
    let preview = if is_text {
        text.chars().take(120).collect()
    } else {
        c["name"].as_str().unwrap_or_default().to_owned()
    };
    let id = key
        .get(..16)
        .and_then(|s| u64::from_str_radix(s, 16).ok())
        .unwrap_or_default();
    json!({"key":key,"source":tagged(key),"id":id,"circle":circle,"circle_id":tagged(circle),
        "is_text":is_text,"text":text,"preview":preview,"files":files,"note":c["note"],
        "is_local":c["mine"],"owner_label":c["owner"],"total_bytes":c["size"],"created_at_ms":c["time"]})
}

impl BackendState {
    pub(super) fn drive_tables(&mut self) {
        let reconnect = !self.reconnect_paused
            && (!self.tea.circles.is_empty() || self.tea.engine.has_pending_sync())
            && self.discovered.values().any(|peer| peer.supports_tables);
        let node = reconnect.then(|| self.ensure_client_node().ok()).flatten();
        let nearby = self
            .discovered
            .values()
            .filter(|d| !self.reconnect_paused && d.supports_tables)
            .filter_map(|d| Some((d.fingerprint.as_str(), d.addr.parse().ok()?)));
        self.tea.engine.tick(node.as_ref(), nearby);
    }

    pub(super) fn invite_table(
        &mut self,
        id: &str,
        device: &str,
        code: Option<&str>,
        addr: Option<&str>,
    ) {
        let Some(peer) = self.discovered.get(device).filter(|p| {
            p.supports_tables
                && code == Some(p.fingerprint.as_str())
                && addr == Some(p.addr.as_str())
                && !self.personal.has_code(&p.fingerprint)
        }) else {
            self.push_toast("warn", "无法邀请", "附近设备已变化，请重新选择。", None);
            return;
        };
        let circle = tagged(id);
        let target = (circle.clone(), peer.fingerprint.clone());
        if self.tea.outgoing.contains_key(&target) {
            return;
        }
        let request =
            json!({"action":"invite","circle":id,"addr":peer.addr,"code":peer.fingerprint});
        let pending = json!({"circle_id":circle,"target_device_id":device,"target_fingerprint":peer.fingerprint,"sent_at_ms":now_epoch_ms()});
        match self.ensure_client_node() {
            Ok(node) => {
                self.tea.outgoing.insert(target, pending);
                self.tea.engine.command(request, Some(node));
                self.push_state();
            }
            Err(e) => self.push_toast("error", "无法邀请", &e, None),
        }
    }

    pub(super) fn handle_table_event(&mut self, ev: &Value) {
        let text = |name: &str| ev[name].as_str().unwrap_or_default();
        match text("event") {
            "catalog" => {
                self.trust_store
                    .sync_table_peers(self.tea.engine.authorized_peers());
                let added = self.tea.update_catalog(ev, &self.config, self.hub_client.as_ref());
                self.push_state();
                self.table_arrivals(ev, added);
                return;
            }
            "invitation" => {
                self.tea.invitation = Some(PendingCircleInviteDto {
                    pending_invite_id: tagged(text("token")),
                    invite_id: 0,
                    circle_id: tagged(text("circle")),
                    circle_name: text("title").to_owned(),
                    preset: if ev["expires"].is_number() {
                        CirclePreset::Guest
                    } else {
                        CirclePreset::Home
                    },
                    inviter_device_id: text("name").to_owned(),
                    inviter_owner: String::new(),
                    inviter_fingerprint: text("code").to_owned(),
                    remote_addr: text("addr").to_owned(),
                    expires_at_ms: ev["expires"].as_u64(),
                    received_at_ms: now_epoch_ms(),
                });
            }
            "dismiss" => {
                self.tea
                    .invitation
                    .take_if(|p| p.pending_invite_id == tagged(text("token")));
            }
            "created" => {
                self.push_event(
                    "circle_created",
                    &json!({"circle_id":tagged(text("circle"))}),
                );
            }
            "invite_finished" => {
                self.tea
                    .outgoing
                    .remove(&(tagged(text("circle")), text("code").to_owned()));
            }
            "message" => {
                let level = if ev["error"] == true { "error" } else { "info" };
                self.push_toast(level, "共享茶几", text("message"), None);
            }
            "saved" => {
                self.tea.transfer(ev);
                self.record_table_files(ev);
            }
            "failed" => {
                self.tea.transfer(ev);
                self.push_toast("warn", "未能拿取原件", text("message"), None);
            }
            "progress" | "drop_finished" => self.tea.transfer(ev),
            _ => return,
        }
        self.push_state();
    }

    fn record_table_files(&mut self, ev: &Value) {
        let Some(paths) = ev["paths"].as_array() else {
            return;
        };
        for (index, path) in paths.iter().filter_map(Value::as_str).take(30).enumerate() {
            let file = std::path::Path::new(path);
            let id = self.next_shelf_file_id;
            self.next_shelf_file_id = id.saturating_add(1);
            self.shelf_files.insert(
                0,
                ShelfLandingDto {
                    id,
                    relative_path: file
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    saved_path: path.to_owned(),
                    bytes: file.metadata().map_or(0, |m| m.len()),
                    elapsed_ms: ev["elapsed_ms"].as_u64().unwrap_or_default(),
                    blake3: ev["hashes"][index]
                        .as_str()
                        .unwrap_or_default()
                        .chars()
                        .take(12)
                        .collect(),
                    ts_ms: now_epoch_ms(),
                },
            );
        }
        self.shelf_files.truncate(30);
        self.push_toast(
            "ok",
            "已保存到收件箱",
            &format!("已校验并接收 {} 个文件", paths.len()),
            Some("share"),
        );
    }

    fn table_arrivals(&mut self, event: &Value, added: Vec<String>) {
        let added: HashSet<_> = added.into_iter().collect();
        let notify =
            self.tea.initialized && self.config.table_drawer_mode != super::DrawerMode::Off;
        self.tea.initialized = true;
        let Some(cards) = event["cards"].as_array() else {
            return;
        };
        let mut notified = false;
        for card in cards
            .iter()
            .filter(|c| c["key"].as_str().is_some_and(|k| added.contains(k)))
        {
            if let Some(data) = card["preview"].as_str()
                && let Some(item) = self.tea.cards.iter().find(|it| it["key"] == card["key"])
                && let Ok(bytes) = STANDARD.decode(data)
                && let Some((width, height, rgba)) = decode_png_to_rgba(&bytes)
            {
                let _ = self.proxy.send_event(UiPushEvent::TableThumbnail {
                    key: storage_key(item),
                    index: 0,
                    width,
                    height,
                    rgba,
                });
            }
            if notify && !notified && card["mine"] == false {
                let summary = format!("{} 放入了新内容", card["owner"].as_str().unwrap_or("成员"));
                let _ = self.proxy.send_event(UiPushEvent::TableDrawerPeek {
                    circle_id: tagged(card["circle"].as_str().unwrap_or_default()),
                    summary,
                });
                notified = true;
            }
        }
    }
}

#[cfg(test)]
mod tests;
