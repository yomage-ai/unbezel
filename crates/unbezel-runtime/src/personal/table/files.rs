//! Every request has its own QUIC stream. Only a signed card selects the
//! source, name, exact length and digest. Peer input never selects a path.
use super::{
    Change, Records, Result, Tables,
    link::{read, send},
    log::{Card, nonce, now, valid_name},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};
use unbezel_transport::PeerSession;

#[derive(Serialize, Deserialize, PartialEq)]
struct Request {
    circle: String,
    key: String,
    transfer: [u8; 16],
}

const CHUNK: usize = 128 * 1024;
const STALL: Duration = Duration::from_secs(30);

pub(super) fn valid_preview(s: &str) -> bool {
    if s.len() > 220_000 {
        return false;
    }
    let Ok(data) = STANDARD.decode(s) else {
        return false;
    };
    let mut decoder = png::Decoder::new(data.as_slice());
    decoder.set_limits(png::Limits { bytes: 1024 * 1024 });
    let Ok(mut reader) = decoder.read_info() else {
        return false;
    };
    let info = reader.info();
    (1..=192).contains(&info.width)
        && (1..=192).contains(&info.height)
        && info.animation_control.is_none()
        && reader.next_frame(&mut vec![0; 192 * 192 * 4]).is_ok()
}

#[derive(Deserialize)]
pub(super) struct Post {
    text: Option<String>,
    note: Option<String>,
    position: Option<[f32; 2]>,
    request_id: Option<String>,
    path: Option<PathBuf>,
    #[serde(default)]
    paths: Vec<PathBuf>,
    /// Private copies made by the caller. Each one is reported back as `staged` for cleanup.
    #[serde(default)]
    staged: Vec<PathBuf>,
    width: Option<u32>,
    height: Option<u32>,
    rgba: Option<String>,
}

// A batch is one immutable byte stream in manifest order. The signature
// binds both its digest and every file boundary, including zero-byte files.
pub(super) fn valid_manifest(card: &Card) -> bool {
    if card.files.is_empty() {
        return true;
    }
    let mut names = std::collections::BTreeSet::new();
    card.hash.is_some()
        && card.files.len() <= 2000
        && card.files.iter().all(|(name, _)| {
            name.split('/').count() <= 17
                && name.split('/').all(valid_name)
                && unbezel_transport::sanitize_relative_path(name).is_ok()
                && names.insert(name.to_lowercase())
        })
        && card
            .files
            .iter()
            .try_fold(0u64, |n, (_, size)| n.checked_add(*size))
            == Some(card.size)
}

fn stage(paths: &[(String, PathBuf)], dir: &Path, card: &mut Card) -> Result<NamedTempFile> {
    let mut out = NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0; CHUNK];
    for (name, path) in paths {
        let mut src = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut size = 0;
        loop {
            let n = src.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            size += n as u64;
        }
        card.size += size;
        card.files.push((name.clone(), size));
    }
    paths[0]
        .0
        .split('/')
        .next()
        .ok_or("文件名无效")?
        .clone_into(&mut card.name);
    if paths.len() == 1 && card.name == paths[0].0 {
        card.files.clear();
    }
    card.hash = Some(hasher.finalize().to_hex().to_string());
    if !valid_manifest(card) {
        return Err("文件名重复或目录结构无效".into());
    }
    out.as_file().sync_all().map_err(|e| e.to_string())?;
    Ok(out)
}

impl Tables {
    pub(super) fn original(&self, key: &str) -> PathBuf {
        self.0.dir.join("originals").join(key)
    }

    pub(super) async fn publish_card(&self, circle: String, mut post: Post) -> Result<()> {
        let mut staged = std::mem::take(&mut post.staged);
        staged.extend(post.path.take());
        post.paths.extend(staged.iter().cloned());
        let request = post.request_id.clone();
        let result = async {
            let nonce = if let Some(id) = post.request_id.as_deref() {
                let mut bytes = [0; 16];
                bytes.copy_from_slice(&blake3::hash(id.as_bytes()).as_bytes()[..16]);
                bytes
            } else {
                nonce()?
            };
            if self
                .board(&circle)?
                .cards
                .values()
                .any(|(fp, _, c)| fp == self.me() && c.nonce == nonce)
            {
                self.snapshot();
                return Ok(());
            }
            let paths = if post.paths.is_empty() {
                Vec::new()
            } else {
                let (_, paths) = crate::hub::collect_table_files(&post.paths).await?;
                if paths.is_empty() {
                    return Err("没有可读取的文件".into());
                }
                paths
            };
            let this = self.clone();
            let circle = circle.clone();
            tokio::task::spawn_blocking(move || this.publish(&circle, post, &paths, nonce))
                .await
                .map_err(|e| e.to_string())?
        }
        .await;
        for path in staged {
            self.event(&json!({"event":"staged","path":path}));
        }
        if let Some(id) = request {
            self.event(
                &json!({"event":"posted","circle":circle,"request_id":id,"ok":result.is_ok()}),
            );
        }
        result
    }

    fn publish(
        &self,
        circle: &str,
        post: Post,
        paths: &[(String, PathBuf)],
        nonce: [u8; 16],
    ) -> Result<()> {
        let mut file = None;
        let mut card = Card {
            name: "便签".into(),
            text: post.text.unwrap_or_default(),
            note: post.note.filter(|n| !n.trim().is_empty()),
            files: Vec::new(),
            slot: None,
            hash: None,
            size: 0,
            preview: None,
            time: now(),
            nonce,
        };
        if !paths.is_empty() {
            file = Some(stage(paths, &self.0.dir, &mut card)?);
            let pixels = post.width.zip(post.height).zip(post.rgba);
            card.preview = pixels.and_then(|((w, h), rgba)| {
                crate::mobile_link::png64(w, h, &STANDARD.decode(rgba).ok()?)
            });
        } else if card.text.starts_with("https://") || card.text.starts_with("http://") {
            card.name = "链接".into();
        }
        let mut created = None;
        let result = self.edit(|db| {
            let board = db
                .get_mut(circle)
                .filter(|b| b.live(self.me()))
                .ok_or("茶几已不可用")?;
            if board
                .cards
                .values()
                .any(|(fp, _, c)| fp == self.me() && c.nonce == nonce)
            {
                return Ok(false);
            }
            let taken: std::collections::BTreeSet<_> = board.slots().into_values().collect();
            card.slot = (0..4096).find(|slot| !taken.contains(slot));
            let (key, record) = self.issue(circle, board, Change::Post(card))?;
            let mut records = Records::from([(key.clone(), record)]);
            if let Some(position) = post.position {
                let (id, layout) = self.issue(
                    circle,
                    board,
                    Change::Layout {
                        key: key.clone(),
                        position,
                        revision: board.next_revision(),
                    },
                )?;
                records.insert(id, layout);
            }
            Arc::make_mut(board).merge(circle, records, self.me())?;
            if let Some(tmp) = file {
                let original = self.original(&key);
                tmp.persist_noclobber(&original)
                    .map_err(|e| e.to_string())?;
                created = Some(original);
            }
            Ok(true)
        });
        if result.is_err()
            && let Some(path) = created
        {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    fn check(&self, r: &Request, source: &str, target: &str) -> Result<()> {
        let db = self.0.db.borrow();
        let board = db
            .get(&r.circle)
            .filter(|b| b.live(source) && b.live(target))
            .ok_or("茶几访问已结束")?;
        if !board
            .cards
            .get(&r.key)
            .is_some_and(|(fp, _, card)| fp == source && card.hash.is_some())
        {
            return Err("文件已撤回".into());
        }
        Ok(())
    }

    pub(super) async fn serve(&self, session: &Arc<PeerSession>) -> Result<()> {
        let mut jobs = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                streams=session.table_stream(false),if jobs.len()<4=>{
                    let (tx,rx)=streams.map_err(|e|e.to_string())?;
                    let this=self.clone();
                    let session=session.clone();
                    jobs.spawn(async move {this.offer(&session,tx,rx).await});
                }
                _=jobs.join_next(),if !jobs.is_empty()=>{}
            }
        }
    }

    async fn offer(
        &self,
        session: &PeerSession,
        mut tx: SendStream,
        mut rx: RecvStream,
    ) -> Result<()> {
        let r: Request = timeout(STALL, read(&mut rx, 1024))
            .await
            .map_err(|_| "请求超时")??;
        let fp = session.remote_fingerprint().full_hex();
        self.check(&r, self.me(), &fp)?;
        let mut file = tokio::fs::File::open(self.original(&r.key))
            .await
            .map_err(|e| e.to_string())?;
        let _ = tx.set_priority(-10);
        send(&mut tx, &r).await?;
        let mut buf = vec![0; CHUNK];
        loop {
            if !self.allowed(session) {
                return Err("设备已离线".into());
            }
            self.check(&r, self.me(), &fp)?;
            let n = file.read(&mut buf).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            timeout(STALL, tx.write_all(&buf[..n]))
                .await
                .map_err(|_| "传输超时")?
                .map_err(|e| e.to_string())?;
        }
        tx.finish().map_err(|e| e.to_string())?;
        // Hold the upload slot until QUIC has delivered the last buffered bytes.
        timeout(STALL, tx.stopped())
            .await
            .map_err(|_| "传输超时")?
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub(super) async fn take(&self, circle: String, key: String) {
        if !self.0.downloads.lock().unwrap().insert(key.clone()) {
            return;
        }
        let inbox = self.0.inbox.lock().unwrap().clone();
        let started = Instant::now();
        let result = self.download(circle, key.clone(), &inbox, false).await;
        self.0.downloads.lock().unwrap().remove(&key);
        match result {
            Ok((paths, hash, hashes)) => {
                self.event(&json!({"event":"saved","key":key,"paths":paths,"hash":hash,
                    "hashes":hashes,"elapsed_ms":started.elapsed().as_millis()}));
            }
            Err(message) => self.event(&json!({"event":"failed","key":key,"message":message})),
        }
    }

    /// Finder and Explorer request content only after a drop has a destination.
    /// The caller owns the private staging directory for the duration of the drag.
    pub async fn stage_drop(&self, circle: String, key: String) -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        if !self.0.downloads.lock().unwrap().insert(key.clone()) {
            return Err("文件正在接收".into());
        }
        let result = self.download(circle, key.clone(), dir.path(), true).await;
        self.0.downloads.lock().unwrap().remove(&key);
        self.event(&json!({"event":"drop_finished","key":key,"ok":result.is_ok()}));
        result.map(|_| dir)
    }

    async fn download(
        &self,
        circle: String,
        key: String,
        dir: &Path,
        staging: bool,
    ) -> Result<(Vec<PathBuf>, String, Vec<String>)> {
        let b = self.board(&circle)?;
        let (fp, _, card) = b.cards.get(&key).ok_or("找不到原件")?;
        let r = Request {
            circle,
            key,
            transfer: nonce()?,
        };
        self.check(&r, fp, self.me())?;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let tmp = NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        let hash = self.receive(&r, fp, card, &tmp).await?;
        let mut buf = vec![0; CHUNK];
        if card.files.is_empty() {
            let _guard = self.0.writer.lock().unwrap();
            self.check(&r, fp, self.me())?;
            return Ok((
                vec![save_download(tmp, dir, &card.name)?],
                hash.clone(),
                vec![hash],
            ));
        }
        let batch = if staging {
            None
        } else {
            Some(
                tempfile::Builder::new()
                    .prefix("Unbezel-")
                    .tempdir_in(dir)
                    .map_err(|e| e.to_string())?,
            )
        };
        let root = batch.as_ref().map_or(dir, |d| d.path());
        let mut src = tokio::fs::File::from_std(tmp.reopen().map_err(|e| e.to_string())?);
        let mut paths = vec![];
        let mut hashes = vec![];
        for (name, size) in &card.files {
            self.check(&r, fp, self.me())?;
            let path = root
                .join(unbezel_transport::sanitize_relative_path(name).map_err(|e| e.to_string())?);
            tokio::fs::create_dir_all(path.parent().ok_or("目录无效")?)
                .await
                .map_err(|e| e.to_string())?;
            let mut dest = tokio::fs::File::create_new(&path)
                .await
                .map_err(|e| e.to_string())?;
            let mut remaining = *size;
            let mut digest = blake3::Hasher::new();
            while remaining > 0 {
                self.check(&r, fp, self.me())?;
                let n = remaining.min(CHUNK as u64) as usize;
                src.read_exact(&mut buf[..n])
                    .await
                    .map_err(|_| "文件不完整")?;
                digest.update(&buf[..n]);
                dest.write_all(&buf[..n]).await.map_err(|e| e.to_string())?;
                remaining -= n as u64;
            }
            hashes.push(digest.finalize().to_hex().to_string());
            dest.sync_all().await.map_err(|e| e.to_string())?;
            paths.push(path);
        }
        let _guard = self.0.writer.lock().unwrap();
        self.check(&r, fp, self.me())?;
        if let Some(batch) = batch {
            let _ = batch.keep();
        }
        Ok((paths, hash, hashes))
    }

    async fn receive(
        &self,
        r: &Request,
        fp: &str,
        card: &Card,
        tmp: &NamedTempFile,
    ) -> Result<String> {
        let mut file = tokio::fs::File::from_std(tmp.reopen().map_err(|e| e.to_string())?);
        // Pin just this source until EOF, even if disk I/O pauses the reader.
        let source = if fp == self.me() {
            None
        } else {
            Some(self.source_session(fp, &r.circle).await?)
        };
        let mut stream = self.open_source(r, source.as_deref()).await?;
        let mut buf = vec![0; CHUNK];
        let mut hasher = blake3::Hasher::new();
        let mut total = 0u64;
        let start = Instant::now();
        let mut last = None;
        loop {
            self.check(r, fp, self.me())?;
            let n = timeout(STALL, stream.read(&mut buf))
                .await
                .map_err(|_| "传输超时")?
                .map_err(|_| "传输中断，请重试")?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > card.size {
                return Err("文件大小不匹配".into());
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n]).await.map_err(|e| e.to_string())?;
            if last.is_none_or(|t: Instant| t.elapsed().as_millis() > 150) {
                last = Some(Instant::now());
                self.event(
                    &json!({"event":"progress","key":r.key,"fraction":total as f64/card.size as f64,
                    "rate":(total as f64/start.elapsed().as_secs_f64().max(0.001)) as u64}),
                );
            }
        }
        let hash = hasher.finalize().to_hex().to_string();
        if total != card.size || card.hash.as_deref() != Some(&hash) {
            return Err("文件校验失败，请重试".into());
        }
        file.sync_all().await.map_err(|e| e.to_string())?;
        Ok(hash)
    }

    async fn open_source(
        &self,
        r: &Request,
        source: Option<&PeerSession>,
    ) -> Result<Box<dyn tokio::io::AsyncRead + Send + Unpin>> {
        let Some(session) = source else {
            return Ok(Box::new(
                tokio::fs::File::open(self.original(&r.key))
                    .await
                    .map_err(|_| "找不到本机原件")?,
            ));
        };
        if !self.allowed(session) {
            return Err("来源设备离线".into());
        }
        let mut rx = timeout(STALL, async {
            let (mut tx, rx) = session
                .table_stream(true)
                .await
                .map_err(|_| "来源设备离线")?;
            send(&mut tx, r).await?;
            tx.finish().map_err(|e| e.to_string())?;
            Ok::<_, String>(rx)
        })
        .await
        .map_err(|_| "连接超时")??;
        let receipt: Request = timeout(STALL, read(&mut rx, 1024))
            .await
            .map_err(|_| "请求超时")?
            .map_err(|_| "无法获取原件，请重试")?;
        if receipt != *r {
            return Err("文件与请求不符".into());
        }
        Ok(Box::new(rx))
    }
}

fn save_download(tmp: NamedTempFile, dir: &Path, name: &str) -> Result<PathBuf> {
    let mut temp = tmp;
    for i in 0..1000 {
        let dest = if i == 0 {
            dir.join(name)
        } else {
            dir.join(format!("({i}) {name}"))
        };
        match temp.persist_noclobber(&dest) {
            Ok(_) => return Ok(dest),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => temp = e.file,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("同名文件过多".into())
}
