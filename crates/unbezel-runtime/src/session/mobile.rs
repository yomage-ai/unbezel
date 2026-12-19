//! Single-peer mobile client. The catalog and transfer handles die with the session.
use super::{
    Arc, ControlMessage, Duration, FileEntry, HashMap, Instant, LivePeerRuntime, Ordering, PathBuf,
    PayloadId, RuntimeNotification,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use unbezel_proto::{
    MobileTable as Msg, Platform, SharedTableItem as Item, SharedTableKind as Kind, TableContent,
};

#[derive(Default)]
pub(super) struct Board {
    gateway: bool,
    circles: Vec<(String, String)>,
    cards: HashMap<String, Item>,
    pub(super) meters: crate::table_drop::TableDrops,
    downloads: HashMap<PayloadId, Download>,
    uploads: HashMap<PayloadId, (String, Option<PathBuf>, Instant)>,
    next: u64,
    last: Option<Instant>,
}
struct Download {
    key: String,
    meter: Arc<crate::TableMeter>,
    total: u64,
    remaining: usize,
    last_bytes: u64,
    last_activity: Instant,
    sample: Instant,
    paths: Vec<PathBuf>,
}
fn epoch() -> u64 {
    std::time::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis() as u64
}
fn key(i: &Item) -> String {
    format!("{}:{}:{}", i.source, i.id.0, i.created_at_ms)
}
fn png64(w: u32, h: u32, rgba: &[u8]) -> Option<String> {
    if !(1..=192).contains(&w) || !(1..=192).contains(&h) || rgba.len() != (w * h * 4) as usize {
        return None;
    }
    let mut data = vec![];
    let mut enc = png::Encoder::new(&mut data, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    enc.write_header().ok()?.write_image_data(rgba).ok()?;
    Some(STANDARD.encode(data))
}

impl LivePeerRuntime {
    pub(super) fn is_mobile(&self) -> bool {
        matches!(
            self.local_device.platform,
            Platform::Android | Platform::Ios
        )
    }
    fn emit_table(&self, value: Value) {
        let _ = self.notify_tx.send(RuntimeNotification::MobileTable(value));
    }
    fn table_error(&self, text: &str) {
        self.emit_table(json!({"event":"message","message":text}));
    }
    pub(super) fn table_refresh(&mut self) {
        for circle_id in [crate::MOBILE_PROBE, crate::META_PROBE] {
            let _ = self.enqueue_control(ControlMessage::TableSyncRequest {
                circle_id: circle_id.into(),
            });
        }
        if !self.table.gateway {
            for (id, _) in &self.table.circles {
                let _ = self.enqueue_control(ControlMessage::TableSyncRequest {
                    circle_id: id.clone(),
                });
            }
        }
    }
    fn emit_catalog(&self) {
        let mut rows: Vec<_> = self.table.cards.values().collect();
        rows.sort_by_key(|i| (std::cmp::Reverse(i.created_at_ms), &i.source, i.id));
        let cards:Vec<_>=rows.into_iter().map(|i|{
            let (name,text)=match &i.kind{
                Kind::Files{entries}=>(entries.first().map_or("文件",|e|e.relative_path.as_str()),""),
                Kind::TextSnippet{text,..}=>("便签",text.as_str())
            };
            json!({"key":key(i),"circle":i.circle_id,"name":name,"owner":i.owner_label,"text":text,"count":i.file_count(),"size":i.total_bytes,"note":i.note})
        }).collect();
        self.emit_table(json!({"event":"catalog","gateway":self.table.gateway,"circles":self.table.circles,"cards":cards}));
    }
    fn add_card(&mut self, item: Item) {
        if item.is_expired(epoch()) || (!self.table.gateway && item.source != self.remote_device.id)
        {
            return;
        }
        if !self.table.circles.iter().any(|c| c.0 == item.circle_id) {
            if self.table.gateway {
                return;
            }
            self.table
                .circles
                .push((item.circle_id.clone(), item.circle_id.clone()));
        }
        self.table
            .cards
            .retain(|_, old| old.source != item.source || old.id != item.id);
        if self.table.cards.len() < 512 {
            self.table.cards.insert(key(&item), item);
        }
    }
    pub(super) fn table_message(&mut self, msg: ControlMessage) {
        match msg {
            ControlMessage::MobileTable(m) => match *m {
                Msg::Directory(circles) => {
                    if !self.table.gateway {
                        self.table.cards.clear();
                    }
                    self.table.gateway = true;
                    self.table
                        .cards
                        .retain(|_, i| circles.iter().any(|c| c.0 == i.circle_id));
                    self.table.circles = circles;
                }
                Msg::Snapshot { circle, items } if self.table.gateway => {
                    self.table.cards.retain(|_, i| i.circle_id != circle);
                    for item in items.into_iter().filter(|i| i.circle_id == circle) {
                        self.add_card(item);
                    }
                }
                Msg::Result { transfer, error } => {
                    if self.table.uploads.remove(&transfer).is_some() {
                        self.table_error(error.as_deref().unwrap_or("已放到共享茶几"));
                    } else if let Some(d) = self.table.downloads.remove(&transfer) {
                        self.emit_table(json!({"event":"failed","key":d.key,"message":error}));
                    }
                    return;
                }
                _ => return,
            },
            ControlMessage::TableSyncRequest { circle_id }
                if !self.table.gateway && !circle_id.starts_with('\0') =>
            {
                if !self.table.circles.iter().any(|c| c.0 == circle_id) {
                    self.table
                        .circles
                        .push((circle_id.clone(), circle_id.clone()));
                    let _ = self.enqueue_control(ControlMessage::TableSyncRequest { circle_id });
                }
            }
            ControlMessage::TableSyncSnapshot { circle_id, items } if !self.table.gateway => {
                self.table.cards.retain(|_, i| i.circle_id != circle_id);
                for i in items {
                    if i.circle_id == circle_id {
                        self.add_card(i);
                    }
                }
            }
            ControlMessage::TableItemPublished(i) if !self.table.gateway => self.add_card(*i),
            ControlMessage::TableItemRemoved {
                circle_id,
                payload_id,
            } if !self.table.gateway => {
                self.table
                    .cards
                    .retain(|_, i| i.circle_id != circle_id || i.id != payload_id);
            }
            ControlMessage::TableMetadata(meta) => {
                let Some(i) = self.table.cards.values().find(|i| {
                    i.source == meta.source
                        && i.created_at_ms == meta.created_at_ms
                        && i.id == meta.id
                        && i.circle_id == meta.circle_id
                }) else {
                    return;
                };
                match meta.content{
                    TableContent::Layout(l)=>self.emit_table(json!({"event":"layout","key":key(i),"slot":l.slot,"position":l.position,"revision":l.revision})),
                    TableContent::Preview{width,height,rgba}=>if let Some(image)=png64(width,height,&rgba){self.emit_table(json!({"event":"image","key":key(i),"image":image}));}
                }
                return;
            }
            ControlMessage::TableItemTake {
                circle_id,
                payload_id,
            } => {
                self.send_mobile_upload(&circle_id, payload_id);
                return;
            }
            _ => return,
        }
        self.emit_catalog();
    }
    fn send_mobile_upload(&mut self, circle_id: &str, payload_id: PayloadId) {
        if let Some((circle, path, _)) = self.table.uploads.get_mut(&payload_id)
            && *circle == circle_id
            && let Some(path) = path.take()
        {
            let session = self.session.clone();
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let tx = self.notify_tx.clone();
            tokio::spawn(async move {
                if session
                    .send_shelf_file_bulk(payload_id, name, &path)
                    .await
                    .is_err()
                {
                    let _ = tx.send(RuntimeNotification::MobileTable(
                        json!({"event":"message","message":"上传失败，请重试"}),
                    ));
                }
            });
        }
    }

    pub(super) fn table_command(&mut self, json: &str) {
        if !self.is_mobile() {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(json) else {
            return;
        };
        self.table.next = (self.table.next + 1).max(epoch() * 1000);
        let transfer = PayloadId(self.table.next);
        match v["action"].as_str() {
            Some("refresh") => {
                self.table_refresh();
                self.emit_catalog();
            }
            Some("take") => self.take_mobile(&v, transfer),
            Some("post") if self.table.gateway => {
                let Some(circle) = v["circle"]
                    .as_str()
                    .filter(|c| self.table.circles.iter().any(|p| p.0 == *c))
                else {
                    self.table_error("请选择已授权的共享圈");
                    return;
                };
                let path = v["path"].as_str().map(PathBuf::from);
                let kind = if let Some(p) = &path {
                    let Ok(m) = p.metadata() else {
                        self.table_error("无法读取文件");
                        return;
                    };
                    if !m.is_file() {
                        return;
                    }
                    Kind::Files {
                        entries: vec![FileEntry {
                            relative_path: p
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string(),
                            size_bytes: m.len(),
                            is_dir: false,
                        }],
                    }
                } else {
                    let text = v["text"].as_str().unwrap_or_default().trim().to_string();
                    if text.is_empty() {
                        return;
                    }
                    Kind::TextSnippet {
                        preview: text.chars().take(120).collect(),
                        text,
                    }
                };
                let preview = v["rgba"]
                    .as_str()
                    .and_then(|b| STANDARD.decode(b).ok())
                    .map(|rgba| TableContent::Preview {
                        width: v["width"].as_u64().unwrap_or_default() as u32,
                        height: v["height"].as_u64().unwrap_or_default() as u32,
                        rgba,
                    });
                self.table
                    .uploads
                    .insert(transfer, (circle.into(), path, Instant::now()));
                self.table_error("正在放到共享茶几…");
                let _ = self.enqueue_control(ControlMessage::MobileTable(Box::new(Msg::Post {
                    transfer,
                    circle: circle.into(),
                    kind,
                    preview,
                })));
            }
            _ => self.table_error("请先更新已连接的电脑端"),
        }
    }

    fn take_mobile(&mut self, v: &Value, transfer: PayloadId) {
        let Some(k) = v["key"].as_str() else {
            return;
        };
        let Some(item) = self
            .table
            .cards
            .get(k)
            .filter(|i| !i.is_expired(epoch()) && i.file_count() > 0)
        else {
            self.table_error("文件已失效");
            return;
        };
        if self.table.downloads.values().any(|d| d.key == k) {
            return;
        }
        let (id, msg) = if self.table.gateway {
            (
                transfer,
                ControlMessage::MobileTable(Box::new(Msg::Get {
                    source: item.source.clone(),
                    id: item.id,
                    created: item.created_at_ms,
                    transfer,
                })),
            )
        } else {
            (
                item.id,
                ControlMessage::TableItemTake {
                    circle_id: item.circle_id.clone(),
                    payload_id: item.id,
                },
            )
        };
        let now = Instant::now();
        let meter = Arc::new(crate::TableMeter::default());
        self.table.meters.track(id, &meter);
        self.table.downloads.insert(
            id,
            Download {
                key: k.into(),
                meter,
                total: item.total_bytes,
                remaining: item.file_count(),
                sample: now,
                last_bytes: 0,
                last_activity: now,
                paths: vec![],
            },
        );
        self.emit_table(json!({"event":"progress","key":k,"fraction":0.0,"rate":0}));
        let _ = self.enqueue_control(msg);
    }

    pub(super) fn table_received(&mut self, id: PayloadId, path: &std::path::Path) {
        let Some(d) = self.table.downloads.get_mut(&id) else {
            return;
        };
        d.paths.push(path.to_owned());
        d.remaining -= 1;
        d.last_activity = Instant::now();
        if d.remaining == 0 {
            let d = self.table.downloads.remove(&id).unwrap();
            self.emit_table(json!({"event":"saved","key":d.key,"paths":d.paths}));
        }
    }
    pub(super) fn table_tick(&mut self) {
        let now = Instant::now();
        if self
            .table
            .last
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(500))
        {
            return;
        }
        self.table.last = Some(now);
        let prev = self.table.cards.len();
        let time = epoch();
        self.table.cards.retain(|_, i| !i.is_expired(time));
        if self.table.cards.len() != prev {
            self.emit_catalog();
        }
        let uploads = self.table.uploads.len();
        self.table.uploads.retain(|_, (_, p, t)| {
            t.elapsed() < Duration::from_secs(if p.is_some() { 60 } else { 3600 })
        });
        if self.table.uploads.len() != uploads {
            self.table_error("上传超时，请重试");
        }
        self.table.downloads.retain(|_, d| {
            let bytes = d.meter.bytes.load(Ordering::Relaxed);
            let delta = bytes.saturating_sub(d.last_bytes);
            if delta > 0 {
                d.last_activity = now;
            }
            let failed = d.meter.failed.load(Ordering::Acquire)
                || d.last_activity.elapsed() > Duration::from_secs(120);
            let start = d
                .meter
                .started
                .get()
                .copied()
                .unwrap_or(d.sample)
                .max(d.sample);
            let elapsed = now.saturating_duration_since(start).as_secs_f64();
            let rate = if elapsed > 0.0 {
                (delta as f64 / elapsed) as u64
            } else {
                0
            };
            d.last_bytes = bytes;
            d.sample = now;
            let fraction = (bytes as f64 / d.total.max(1) as f64).min(0.99);
            let event = if failed { "failed" } else { "progress" };
            let _ = self.notify_tx.send(RuntimeNotification::MobileTable(json!({
                "event": event, "key": d.key, "rate": rate, "fraction": fraction
            })));
            !failed
        });
    }
}
