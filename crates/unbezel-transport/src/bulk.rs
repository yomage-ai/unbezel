//! M3 Lane-3 bulk payload streaming with streaming BLAKE3 integrity verification
//! and path-traversal-safe atomic file landing.

use std::{
    io::{Read as _, Write as _},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use bytes::Bytes;
use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use unbezel_proto::{CapturedScreen, PayloadId, decode_frame, encode_frame};

use crate::error::TransportError;

/// Stream tag identifying an M3 typed bulk payload stream (clipboard or shelf file).
pub const STREAM_TAG_TYPED_BULK: u8 = 0x03;

/// Maximum metadata header size (64 KiB).
const MAX_META_BYTES: usize = 64 * 1024;

/// Maximum in-memory clipboard payload size accepted over bulk stream (128 MiB).
pub const MAX_CLIPBOARD_BULK_BYTES: u64 = 128 * 1024 * 1024;

/// Chunk size used for streaming files and clipboard bytes over QUIC Lane 3.
pub const BULK_CHUNK_BYTES: usize = 512 * 1024;

/// Bounded pipeline depth for outbound disk-reader -> QUIC writer chunks (4 MiB max in flight).
const FILE_SEND_CHANNEL_DEPTH: usize = 8;

/// Bounded pipeline depth for inbound QUIC reader -> disk-writer chunks.
const FILE_RECV_CHANNEL_DEPTH: usize = 32;

/// Process-local monotonic counter ensuring concurrent `.part` staging files never collide.
static PART_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Handle to an accepted incoming Lane-3 unidirectional bulk stream whose body has not yet been read.
///
/// Spawn a task calling [`IncomingBulkStream::receive`] so large file transfers and small
/// interactive payloads (screenshots, clipboard fetches) execute concurrently without blocking
/// the session's accept loop.
#[derive(Debug)]
pub struct IncomingBulkStream {
    recv: RecvStream,
}

impl IncomingBulkStream {
    pub(crate) fn new(recv: RecvStream) -> Self {
        Self { recv }
    }

    /// Reads, verifies (BLAKE3), and materializes the typed bulk payload into `inbox_dir`.
    pub async fn receive(
        mut self,
        inbox_dir: &Path,
    ) -> Result<ReceivedBulkPayload, TransportError> {
        read_typed_bulk(&mut self.recv, inbox_dir).await
    }
}

/// Descriptor sent at the start of a typed Lane-3 bulk stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BulkPayloadKind {
    Clipboard {
        offer_id: PayloadId,
        mime_type: String,
    },
    ShelfFile {
        payload_id: PayloadId,
        relative_path: String,
    },
    Screenshot {
        request_id: u64,
        width: u32,
        height: u32,
        logical_width: u32,
        logical_height: u32,
        scale_factor_bits: u32,
        mime_type: String,
    },
    DirectFile {
        request_id: u64,
        target_path: String,
        overwrite: bool,
        is_pull_reply: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BulkPayloadHeader {
    kind: BulkPayloadKind,
    total_bytes: u64,
}

/// Completed incoming typed bulk payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceivedBulkPayload {
    Clipboard {
        offer_id: PayloadId,
        mime_type: String,
        bytes: Vec<u8>,
        blake3_hex: String,
        elapsed: Duration,
    },
    ShelfFile {
        payload_id: PayloadId,
        relative_path: String,
        saved_path: PathBuf,
        bytes_transferred: u64,
        blake3_hex: String,
        elapsed: Duration,
    },
    Screenshot {
        request_id: u64,
        width: u32,
        height: u32,
        logical_width: u32,
        logical_height: u32,
        scale_factor_bits: u32,
        mime_type: String,
        bytes: Vec<u8>,
        blake3_hex: String,
        elapsed: Duration,
    },
    DirectFile {
        request_id: u64,
        target_path: String,
        overwrite: bool,
        is_pull_reply: bool,
        staged_path: PathBuf,
        bytes_transferred: u64,
        blake3_hex: String,
        elapsed: Duration,
    },
}

/// Summary of an outbound typed bulk transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentBulkSummary {
    pub bytes_transferred: u64,
    pub blake3_hex: String,
    pub elapsed: Duration,
}

impl SentBulkSummary {
    pub fn mib_per_sec(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64().max(1e-9);
        (self.bytes_transferred as f64) / (1024.0 * 1024.0) / secs
    }
}

/// Streams an in-memory clipboard payload over a QUIC bulk stream with trailing BLAKE3 trailer.
pub async fn write_clipboard_bulk(
    send: &mut SendStream,
    offer_id: PayloadId,
    mime_type: String,
    bytes: &[u8],
) -> Result<SentBulkSummary, TransportError> {
    write_in_memory_bulk(
        send,
        BulkPayloadKind::Clipboard {
            offer_id,
            mime_type,
        },
        bytes,
    )
    .await
}

/// Streams a captured screenshot over a QUIC bulk stream with trailing BLAKE3 trailer.
pub async fn write_screenshot_bulk(
    send: &mut SendStream,
    capture: &CapturedScreen,
) -> Result<SentBulkSummary, TransportError> {
    write_in_memory_bulk(
        send,
        BulkPayloadKind::Screenshot {
            request_id: capture.request_id,
            width: capture.width,
            height: capture.height,
            logical_width: capture.logical_width,
            logical_height: capture.logical_height,
            scale_factor_bits: capture.scale_factor.to_bits(),
            mime_type: capture.mime_type.clone(),
        },
        &capture.bytes,
    )
    .await
}

async fn write_in_memory_bulk(
    send: &mut SendStream,
    kind: BulkPayloadKind,
    bytes: &[u8],
) -> Result<SentBulkSummary, TransportError> {
    let started = Instant::now();
    let header = BulkPayloadHeader {
        kind,
        total_bytes: bytes.len() as u64,
    };

    let hash = if bytes.len() <= BULK_CHUNK_BYTES {
        let encoded_meta = encode_frame(&header)?;
        let meta_len = u32::try_from(encoded_meta.len())
            .map_err(|_| TransportError::Handshake("bulk header too large".to_owned()))?;
        let hash = blake3::hash(bytes);
        let mut frame = Vec::with_capacity(1 + 4 + encoded_meta.len() + bytes.len() + 32);
        frame.push(STREAM_TAG_TYPED_BULK);
        frame.extend_from_slice(&meta_len.to_be_bytes());
        frame.extend_from_slice(&encoded_meta);
        frame.extend_from_slice(bytes);
        frame.extend_from_slice(hash.as_bytes());
        send.write_chunk(Bytes::from(frame)).await?;
        hash
    } else {
        write_typed_header(send, &header).await?;
        let mut hasher = blake3::Hasher::new();
        for chunk in bytes.chunks(BULK_CHUNK_BYTES) {
            hasher.update(chunk);
            send.write_all(chunk).await?;
        }
        let hash = hasher.finalize();
        send.write_all(hash.as_bytes()).await?;
        hash
    };

    send.finish()
        .map_err(|e| TransportError::Handshake(e.to_string()))?;

    Ok(SentBulkSummary {
        bytes_transferred: bytes.len() as u64,
        blake3_hex: hash.to_hex().to_string(),
        elapsed: started.elapsed(),
    })
}

/// Streams a file from disk over a low-priority QUIC stream with pipelined disk I/O + BLAKE3 hashing.
pub async fn write_shelf_file_bulk(
    send: &mut SendStream,
    payload_id: PayloadId,
    relative_path: String,
    source_path: &Path,
) -> Result<SentBulkSummary, TransportError> {
    write_file_bulk_pipelined(
        send,
        BulkPayloadKind::ShelfFile {
            payload_id,
            relative_path,
        },
        source_path,
    )
    .await
}

/// Streams a file from disk for an authorized bidirectional file push or pull operation,
/// pipelining disk reads + BLAKE3 hashing concurrently with QUIC transmission.
pub async fn write_direct_file_bulk(
    send: &mut SendStream,
    request_id: u64,
    target_path: String,
    overwrite: bool,
    is_pull_reply: bool,
    source_path: &Path,
) -> Result<SentBulkSummary, TransportError> {
    write_file_bulk_pipelined(
        send,
        BulkPayloadKind::DirectFile {
            request_id,
            target_path,
            overwrite,
            is_pull_reply,
        },
        source_path,
    )
    .await
}

fn spawn_file_reader_pipeline(
    path_owned: PathBuf,
    meta_tx: oneshot::Sender<std::io::Result<u64>>,
    chunk_tx: mpsc::Sender<std::io::Result<Bytes>>,
) -> tokio::task::JoinHandle<std::io::Result<(u64, blake3::Hash)>> {
    tokio::task::spawn_blocking(move || -> std::io::Result<(u64, blake3::Hash)> {
        let mut file = match std::fs::File::open(&path_owned) {
            Ok(f) => f,
            Err(e) => {
                let _ = meta_tx.send(Err(e));
                return Ok((0, blake3::Hasher::new().finalize()));
            }
        };
        let total_bytes = match file.metadata() {
            Ok(m) => m.len(),
            Err(e) => {
                let _ = meta_tx.send(Err(e));
                return Ok((0, blake3::Hasher::new().finalize()));
            }
        };
        if meta_tx.send(Ok(total_bytes)).is_err() {
            return Ok((0, blake3::Hasher::new().finalize()));
        }

        let parallel_hasher = if total_bytes > BULK_CHUNK_BYTES as u64 {
            let (htx, mut hrx) = mpsc::channel::<Bytes>(FILE_SEND_CHANNEL_DEPTH * 2);
            let (hres_tx, hres_rx) = oneshot::channel::<blake3::Hash>();
            tokio::runtime::Handle::current().spawn_blocking(move || {
                let mut hasher = blake3::Hasher::new();
                while let Some(chunk) = hrx.blocking_recv() {
                    hasher.update(&chunk);
                }
                let _ = hres_tx.send(hasher.finalize());
            });
            Some((htx, hres_rx))
        } else {
            None
        };

        let mut inline_hasher = parallel_hasher.is_none().then(blake3::Hasher::new);
        let mut sent = 0u64;
        loop {
            let mut buf = vec![0u8; BULK_CHUNK_BYTES];
            let mut filled = 0usize;
            while filled < buf.len() {
                match file.read(&mut buf[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        let _ = chunk_tx.blocking_send(Err(e));
                        drop(parallel_hasher);
                        return Ok((sent, blake3::Hasher::new().finalize()));
                    }
                }
            }
            if filled == 0 {
                break;
            }
            buf.truncate(filled);
            sent += filled as u64;
            let bytes = Bytes::from(buf);
            if let Some((ref htx, _)) = parallel_hasher {
                if chunk_tx.blocking_send(Ok(bytes.clone())).is_err()
                    || htx.blocking_send(bytes).is_err()
                {
                    break;
                }
            } else {
                if let Some(ref mut hasher) = inline_hasher {
                    hasher.update(&bytes);
                }
                if chunk_tx.blocking_send(Ok(bytes)).is_err() {
                    break;
                }
            }
        }

        let hash = if let Some((htx, hres_rx)) = parallel_hasher {
            drop(htx);
            hres_rx
                .blocking_recv()
                .map_err(|_| std::io::Error::other("sender blake3 worker exited unexpectedly"))?
        } else {
            inline_hasher
                .unwrap_or_else(blake3::Hasher::new)
                .finalize()
        };
        Ok((sent, hash))
    })
}

async fn write_file_bulk_pipelined(
    send: &mut SendStream,
    kind: BulkPayloadKind,
    source_path: &Path,
) -> Result<SentBulkSummary, TransportError> {
    let started = Instant::now();
    let (meta_tx, meta_rx) = oneshot::channel::<std::io::Result<u64>>();
    let (chunk_tx, mut chunk_rx) = mpsc::channel::<std::io::Result<Bytes>>(FILE_SEND_CHANNEL_DEPTH);
    let reader_task = spawn_file_reader_pipeline(source_path.to_path_buf(), meta_tx, chunk_tx);

    let total_bytes = meta_rx
        .await
        .map_err(|_| {
            TransportError::Handshake("file reader task exited before metadata".to_owned())
        })??;

    write_typed_header(send, &BulkPayloadHeader { kind, total_bytes }).await?;

    while let Some(chunk_res) = chunk_rx.recv().await {
        let chunk = chunk_res?;
        send.write_chunk(chunk).await?;
    }

    let (sent, hash) = reader_task
        .await
        .map_err(|e| TransportError::Handshake(format!("file reader task join failed: {e}")))??;

    if sent != total_bytes {
        return Err(TransportError::Handshake(format!(
            "source file size changed mid-transfer: expected {total_bytes}, sent {sent}"
        )));
    }

    send.write_all(hash.as_bytes()).await?;
    send.finish()
        .map_err(|e| TransportError::Handshake(e.to_string()))?;

    Ok(SentBulkSummary {
        bytes_transferred: sent,
        blake3_hex: hash.to_hex().to_string(),
        elapsed: started.elapsed(),
    })
}

/// Receives a typed bulk stream (clipboard bytes in RAM or shelf file atomically saved into `inbox_dir`)
/// and verifies its trailing 32-byte BLAKE3 hash before returning.
#[allow(clippy::too_many_lines)]
pub async fn read_typed_bulk(
    recv: &mut RecvStream,
    inbox_dir: &Path,
) -> Result<ReceivedBulkPayload, TransportError> {
    let started = Instant::now();
    let mut tag = [0u8; 1];
    recv.read_exact(&mut tag).await?;
    if tag[0] != STREAM_TAG_TYPED_BULK {
        return Err(TransportError::Handshake(format!(
            "expected typed bulk tag {STREAM_TAG_TYPED_BULK:#x}, got {:#x}",
            tag[0]
        )));
    }

    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let meta_len = u32::from_be_bytes(len_buf) as usize;
    if meta_len > MAX_META_BYTES {
        return Err(TransportError::Handshake(format!(
            "bulk metadata header {meta_len} exceeds {MAX_META_BYTES}"
        )));
    }
    let mut meta_bytes = vec![0u8; meta_len];
    recv.read_exact(&mut meta_bytes).await?;
    let header: BulkPayloadHeader = decode_frame(&meta_bytes)?;

    match header.kind {
        BulkPayloadKind::Clipboard {
            offer_id,
            mime_type,
        } => {
            if header.total_bytes > MAX_CLIPBOARD_BULK_BYTES {
                return Err(TransportError::Handshake(format!(
                    "clipboard bulk payload {} exceeds {} byte cap",
                    header.total_bytes, MAX_CLIPBOARD_BULK_BYTES
                )));
            }
            let mut data = vec![0u8; header.total_bytes as usize];
            recv.read_exact(&mut data).await?;
            let actual = blake3::hash(&data);
            verify_trailing_hash(recv, &actual).await?;
            Ok(ReceivedBulkPayload::Clipboard {
                offer_id,
                mime_type,
                bytes: data,
                blake3_hex: actual.to_hex().to_string(),
                elapsed: started.elapsed(),
            })
        }
        BulkPayloadKind::ShelfFile {
            payload_id,
            relative_path,
        } => {
            let safe_rel = sanitize_relative_path(&relative_path)?;
            let final_path = inbox_dir.join(&safe_rel);
            if let Some(parent) = final_path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let seq = PART_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(
                ".{}.{}.{seq}.unbezel.part",
                final_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("payload"),
                payload_id.0
            );
            let tmp_path = final_path.with_file_name(tmp_name);

            let write_res = stream_to_temp_file(recv, &tmp_path, header.total_bytes).await;
            let actual_hash = match write_res {
                Ok(h) => h,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return Err(e);
                }
            };

            #[cfg(windows)]
            if tokio::fs::try_exists(&final_path).await.unwrap_or(false) {
                let _ = tokio::fs::remove_file(&final_path).await;
            }
            if let Err(e) = tokio::fs::rename(&tmp_path, &final_path).await {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(e.into());
            }

            Ok(ReceivedBulkPayload::ShelfFile {
                payload_id,
                relative_path,
                saved_path: final_path,
                bytes_transferred: header.total_bytes,
                blake3_hex: actual_hash.to_hex().to_string(),
                elapsed: started.elapsed(),
            })
        }
        BulkPayloadKind::Screenshot {
            request_id,
            width,
            height,
            logical_width,
            logical_height,
            scale_factor_bits,
            mime_type,
        } => {
            if header.total_bytes > MAX_CLIPBOARD_BULK_BYTES {
                return Err(TransportError::Handshake(format!(
                    "screenshot bulk payload {} exceeds {} byte cap",
                    header.total_bytes, MAX_CLIPBOARD_BULK_BYTES
                )));
            }
            let mut data = vec![0u8; header.total_bytes as usize];
            recv.read_exact(&mut data).await?;
            let actual = blake3::hash(&data);
            verify_trailing_hash(recv, &actual).await?;
            Ok(ReceivedBulkPayload::Screenshot {
                request_id,
                width,
                height,
                logical_width,
                logical_height,
                scale_factor_bits,
                mime_type,
                bytes: data,
                blake3_hex: actual.to_hex().to_string(),
                elapsed: started.elapsed(),
            })
        }
        BulkPayloadKind::DirectFile {
            request_id,
            target_path,
            overwrite,
            is_pull_reply,
        } => {
            let staging_dir = inbox_dir.join(".unbezel-staging");
            tokio::fs::create_dir_all(&staging_dir).await?;
            let seq = PART_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let staged_path =
                staging_dir.join(format!(".direct-{request_id}-{nonce}-{seq}.part"));

            let write_res = stream_to_temp_file(recv, &staged_path, header.total_bytes).await;
            let actual_hash = match write_res {
                Ok(h) => h,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&staged_path).await;
                    return Err(e);
                }
            };

            Ok(ReceivedBulkPayload::DirectFile {
                request_id,
                target_path,
                overwrite,
                is_pull_reply,
                staged_path,
                bytes_transferred: header.total_bytes,
                blake3_hex: actual_hash.to_hex().to_string(),
                elapsed: started.elapsed(),
            })
        }
    }
}

async fn write_typed_header(
    send: &mut SendStream,
    header: &BulkPayloadHeader,
) -> Result<(), TransportError> {
    let encoded = encode_frame(header)?;
    let len = u32::try_from(encoded.len())
        .map_err(|_| TransportError::Handshake("bulk header too large".to_owned()))?;
    let mut buf = Vec::with_capacity(1 + 4 + encoded.len());
    buf.push(STREAM_TAG_TYPED_BULK);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(&encoded);
    send.write_all(&buf).await?;
    Ok(())
}

type WriterJoinHandle = tokio::task::JoinHandle<std::io::Result<Option<blake3::Hash>>>;
type HasherJoinHandle = tokio::task::JoinHandle<blake3::Hash>;

struct RecvFileWorkers {
    write_tx: mpsc::Sender<Bytes>,
    hash_tx: Option<mpsc::Sender<Bytes>>,
    writer_task: WriterJoinHandle,
    hash_task: Option<HasherJoinHandle>,
}

fn spawn_recv_file_workers(tmp_path: PathBuf, total_bytes: u64) -> RecvFileWorkers {
    let (write_tx, mut write_rx) = mpsc::channel::<Bytes>(FILE_RECV_CHANNEL_DEPTH);
    let use_parallel_hash = total_bytes > BULK_CHUNK_BYTES as u64;

    let (hash_tx, hash_task) = if use_parallel_hash {
        let (htx, mut hrx) = mpsc::channel::<Bytes>(FILE_RECV_CHANNEL_DEPTH);
        let htask = tokio::task::spawn_blocking(move || -> blake3::Hash {
            let mut hasher = blake3::Hasher::new();
            while let Some(chunk) = hrx.blocking_recv() {
                hasher.update(&chunk);
            }
            hasher.finalize()
        });
        (Some(htx), Some(htask))
    } else {
        (None, None)
    };

    let writer_task =
        tokio::task::spawn_blocking(move || -> std::io::Result<Option<blake3::Hash>> {
            let file = std::fs::File::create(&tmp_path)?;
            let mut writer = std::io::BufWriter::with_capacity(BULK_CHUNK_BYTES, file);
            let mut inline_hasher = (!use_parallel_hash).then(blake3::Hasher::new);
            while let Some(chunk) = write_rx.blocking_recv() {
                if let Some(ref mut hasher) = inline_hasher {
                    hasher.update(&chunk);
                }
                writer.write_all(&chunk)?;
            }
            writer.flush()?;
            Ok(inline_hasher.map(|h| h.finalize()))
        });

    RecvFileWorkers {
        write_tx,
        hash_tx,
        writer_task,
        hash_task,
    }
}

async fn drain_recv_workers(writer_task: WriterJoinHandle, hash_task: Option<HasherJoinHandle>) {
    let _ = writer_task.await;
    if let Some(htask) = hash_task {
        let _ = htask.await;
    }
}

async fn stream_to_temp_file(
    recv: &mut RecvStream,
    tmp_path: &Path,
    total_bytes: u64,
) -> Result<blake3::Hash, TransportError> {
    let RecvFileWorkers {
        write_tx,
        mut hash_tx,
        writer_task,
        hash_task,
    } = spawn_recv_file_workers(tmp_path.to_path_buf(), total_bytes);

    let mut remaining = total_bytes;
    let mut pipe_failed = false;
    while remaining > 0 {
        let to_read = usize::try_from(remaining)
            .unwrap_or(BULK_CHUNK_BYTES)
            .min(BULK_CHUNK_BYTES);
        let chunk = match recv.read_chunk(to_read, true).await {
            Ok(Some(c)) => c,
            Ok(None) => {
                drop(write_tx);
                drop(hash_tx);
                drain_recv_workers(writer_task, hash_task).await;
                return Err(TransportError::Handshake(format!(
                    "bulk stream truncated with {remaining} bytes remaining"
                )));
            }
            Err(e) => {
                drop(write_tx);
                drop(hash_tx);
                drain_recv_workers(writer_task, hash_task).await;
                return Err(match e {
                    quinn::ReadError::ConnectionLost(ce) => TransportError::Connection(ce),
                    other => TransportError::Handshake(format!("bulk stream read error: {other}")),
                });
            }
        };
        remaining -= chunk.bytes.len() as u64;
        if let Some(ref htx) = hash_tx
            && htx.send(chunk.bytes.clone()).await.is_err()
        {
            pipe_failed = true;
            break;
        }
        if write_tx.send(chunk.bytes).await.is_err() {
            pipe_failed = true;
            break;
        }
    }
    drop(write_tx);
    drop(hash_tx.take());

    if pipe_failed {
        let io_res = writer_task
            .await
            .map_err(|e| TransportError::Handshake(format!("bulk writer join failed: {e}")))?;
        if let Some(htask) = hash_task {
            let _ = htask.await;
        }
        io_res?;
        return Err(TransportError::Handshake(
            "bulk writer exited before stream completed".to_owned(),
        ));
    }

    // Read trailing 32-byte BLAKE3 digest while writer flushes & closes the temp file
    // and the parallel hasher finalizes the last chunk.
    let mut expected = [0u8; 32];
    let hash_read = recv.read_exact(&mut expected).await;
    let inline_hash = writer_task
        .await
        .map_err(|e| TransportError::Handshake(format!("bulk writer join failed: {e}")))??;
    let actual = if let Some(htask) = hash_task {
        htask
            .await
            .map_err(|e| TransportError::Handshake(format!("bulk hasher join failed: {e}")))?
    } else {
        inline_hash.unwrap_or_else(|| blake3::Hasher::new().finalize())
    };
    hash_read?;

    if actual.as_bytes() != &expected {
        return Err(TransportError::Handshake(
            "BLAKE3 integrity check failed on bulk transfer".to_owned(),
        ));
    }
    Ok(actual)
}

async fn verify_trailing_hash(
    recv: &mut RecvStream,
    actual: &blake3::Hash,
) -> Result<(), TransportError> {
    let mut expected = [0u8; 32];
    recv.read_exact(&mut expected).await?;
    if actual.as_bytes() != &expected {
        return Err(TransportError::Handshake(
            "BLAKE3 integrity check failed on bulk transfer".to_owned(),
        ));
    }
    Ok(())
}

/// Rejects path traversal, absolute roots, and Windows drive prefixes to confine landed files to `inbox_dir`.
pub fn sanitize_relative_path(raw: &str) -> Result<PathBuf, TransportError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(TransportError::Handshake(
            "invalid empty or NUL shelf path".to_owned(),
        ));
    }
    let normalized = raw.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(TransportError::Handshake(format!(
            "unsafe relative shelf path rejected: `{raw}`"
        )));
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(TransportError::Handshake(format!(
                    "unsafe relative shelf path rejected: `{raw}`"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(TransportError::Handshake(format!(
            "empty normalized shelf path: `{raw}`"
        )));
    }
    Ok(clean)
}
