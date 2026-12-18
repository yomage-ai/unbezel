//! M3 Lane-3 bulk payload streaming with streaming BLAKE3 integrity verification
//! and path-traversal-safe atomic file landing.

use std::{
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use unbezel_proto::{CapturedScreen, PayloadId, decode_frame, encode_frame};

use crate::error::TransportError;

/// Stream tag identifying an M3 typed bulk payload stream (clipboard or shelf file).
pub const STREAM_TAG_TYPED_BULK: u8 = 0x03;

/// Maximum metadata header size (64 KiB).
const MAX_META_BYTES: usize = 64 * 1024;

/// Maximum in-memory clipboard payload size accepted over bulk stream (128 MiB).
pub const MAX_CLIPBOARD_BULK_BYTES: u64 = 128 * 1024 * 1024;

/// Chunk size used for streaming files and clipboard bytes over QUIC Lane 3.
pub const BULK_CHUNK_BYTES: usize = 64 * 1024;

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

/// Streams an in-memory clipboard payload over a low-priority QUIC stream with trailing BLAKE3 trailer.
pub async fn write_clipboard_bulk(
    send: &mut SendStream,
    offer_id: PayloadId,
    mime_type: String,
    bytes: &[u8],
) -> Result<SentBulkSummary, TransportError> {
    let started = Instant::now();
    write_typed_header(
        send,
        &BulkPayloadHeader {
            kind: BulkPayloadKind::Clipboard {
                offer_id,
                mime_type,
            },
            total_bytes: bytes.len() as u64,
        },
    )
    .await?;

    let mut hasher = blake3::Hasher::new();
    for chunk in bytes.chunks(BULK_CHUNK_BYTES) {
        hasher.update(chunk);
        send.write_all(chunk).await?;
    }
    let hash = hasher.finalize();
    send.write_all(hash.as_bytes()).await?;
    send.finish()
        .map_err(|e| TransportError::Handshake(e.to_string()))?;

    Ok(SentBulkSummary {
        bytes_transferred: bytes.len() as u64,
        blake3_hex: hash.to_hex().to_string(),
        elapsed: started.elapsed(),
    })
}

/// Streams a captured screenshot over a low-priority QUIC stream with trailing BLAKE3 trailer.
pub async fn write_screenshot_bulk(
    send: &mut SendStream,
    capture: &CapturedScreen,
) -> Result<SentBulkSummary, TransportError> {
    let started = Instant::now();
    write_typed_header(
        send,
        &BulkPayloadHeader {
            kind: BulkPayloadKind::Screenshot {
                request_id: capture.request_id,
                width: capture.width,
                height: capture.height,
                logical_width: capture.logical_width,
                logical_height: capture.logical_height,
                scale_factor_bits: capture.scale_factor.to_bits(),
                mime_type: capture.mime_type.clone(),
            },
            total_bytes: capture.bytes.len() as u64,
        },
    )
    .await?;

    let mut hasher = blake3::Hasher::new();
    for chunk in capture.bytes.chunks(BULK_CHUNK_BYTES) {
        hasher.update(chunk);
        send.write_all(chunk).await?;
    }
    let hash = hasher.finalize();
    send.write_all(hash.as_bytes()).await?;
    send.finish()
        .map_err(|e| TransportError::Handshake(e.to_string()))?;

    Ok(SentBulkSummary {
        bytes_transferred: capture.bytes.len() as u64,
        blake3_hex: hash.to_hex().to_string(),
        elapsed: started.elapsed(),
    })
}

/// Streams a file from disk over a low-priority QUIC stream with streaming BLAKE3 integrity trailer.
pub async fn write_shelf_file_bulk(
    send: &mut SendStream,
    payload_id: PayloadId,
    relative_path: String,
    source_path: &Path,
) -> Result<SentBulkSummary, TransportError> {
    let started = Instant::now();
    let meta = tokio::fs::metadata(source_path).await?;
    let total_bytes = meta.len();

    write_typed_header(
        send,
        &BulkPayloadHeader {
            kind: BulkPayloadKind::ShelfFile {
                payload_id,
                relative_path,
            },
            total_bytes,
        },
    )
    .await?;

    let mut file = tokio::fs::File::open(source_path).await?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; BULK_CHUNK_BYTES];
    let mut sent = 0u64;

    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        send.write_all(&buf[..n]).await?;
        sent += n as u64;
    }

    if sent != total_bytes {
        return Err(TransportError::Handshake(format!(
            "source file size changed mid-transfer: expected {total_bytes}, sent {sent}"
        )));
    }

    let hash = hasher.finalize();
    send.write_all(hash.as_bytes()).await?;
    send.finish()
        .map_err(|e| TransportError::Handshake(e.to_string()))?;

    Ok(SentBulkSummary {
        bytes_transferred: sent,
        blake3_hex: hash.to_hex().to_string(),
        elapsed: started.elapsed(),
    })
}

/// Streams a file from disk for an authorized bidirectional file push or pull operation,
/// appending a trailing 32-byte BLAKE3 integrity digest.
pub async fn write_direct_file_bulk(
    send: &mut SendStream,
    request_id: u64,
    target_path: String,
    overwrite: bool,
    is_pull_reply: bool,
    source_path: &Path,
) -> Result<SentBulkSummary, TransportError> {
    let started = Instant::now();
    let meta = tokio::fs::metadata(source_path).await?;
    let total_bytes = meta.len();

    write_typed_header(
        send,
        &BulkPayloadHeader {
            kind: BulkPayloadKind::DirectFile {
                request_id,
                target_path,
                overwrite,
                is_pull_reply,
            },
            total_bytes,
        },
    )
    .await?;

    let mut file = tokio::fs::File::open(source_path).await?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; BULK_CHUNK_BYTES];
    let mut sent = 0u64;

    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        send.write_all(&buf[..n]).await?;
        sent += n as u64;
    }

    if sent != total_bytes {
        return Err(TransportError::Handshake(format!(
            "source file size changed mid-transfer: expected {total_bytes}, sent {sent}"
        )));
    }

    let hash = hasher.finalize();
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
            let tmp_name = format!(
                ".{}.unbezel.part",
                final_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("payload")
            );
            let tmp_path = final_path.with_file_name(tmp_name);

            let write_res =
                stream_to_temp_file(recv, &tmp_path, header.total_bytes).await;
            let actual_hash = match write_res {
                Ok(h) => h,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return Err(e);
                }
            };

            if tokio::fs::try_exists(&final_path).await.unwrap_or(false) {
                let _ = tokio::fs::remove_file(&final_path).await;
            }
            tokio::fs::rename(&tmp_path, &final_path).await?;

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
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let staged_path = staging_dir.join(format!(".direct-{request_id}-{nonce}.part"));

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
    send.write_all(&[STREAM_TAG_TYPED_BULK]).await?;
    send.write_all(&len.to_be_bytes()).await?;
    send.write_all(&encoded).await?;
    Ok(())
}

async fn stream_to_temp_file(
    recv: &mut RecvStream,
    tmp_path: &Path,
    total_bytes: u64,
) -> Result<blake3::Hash, TransportError> {
    let mut file = tokio::fs::File::create(tmp_path).await?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; BULK_CHUNK_BYTES];
    let mut remaining = total_bytes;

    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        recv.read_exact(&mut buf[..to_read]).await?;
        hasher.update(&buf[..to_read]);
        file.write_all(&buf[..to_read]).await?;
        remaining -= to_read as u64;
    }
    file.flush().await?;
    drop(file);

    let actual = hasher.finalize();
    verify_trailing_hash(recv, &actual).await?;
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
