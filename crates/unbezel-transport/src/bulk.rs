//! M3/Wave-2 Lane-3 bulk payload streaming with:
//! - Streaming BLAKE3 integrity verification & path-traversal-safe atomic file landing,
//! - Adaptive zero-waste LZ4 block compression (`STREAM_TAG_TYPED_BULK_V2 = 0x05`) with
//!   full backwards compatibility for legacy raw streams (`STREAM_TAG_TYPED_BULK = 0x03`),
//! - 4-stream parallel byte-range striping (`STREAM_TAG_STRIPED_BULK = 0x06`) with parallel
//!   BLAKE3 subtree hashing (`blake3::hazmat`) for large files (`>= 16 MiB`).

use std::{
    collections::HashMap,
    fs::File,
    io::{Read as _, Write as _},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use blake3::hazmat::{
    ChainingValue, HasherExt as _, Mode, merge_subtrees_non_root, merge_subtrees_root,
};
use bytes::Bytes;
use quinn::{Connection, RecvStream, SendStream, VarInt};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::timeout,
};
use unbezel_proto::{CapturedScreen, PayloadId, decode_frame, encode_frame};

use crate::{
    compress::{
        ADAPTIVE_PROBE_BYTES, adaptive_budget_len, compress_block_into, decompress_block_into,
        is_compressible_probe,
    },
    error::TransportError,
    storage,
};

/// Stream tag identifying a legacy M3 raw typed bulk payload stream.
pub const STREAM_TAG_TYPED_BULK: u8 = 0x03;

/// Stream tag identifying a Wave-2 framed adaptive-LZ4 typed bulk payload stream.
pub const STREAM_TAG_TYPED_BULK_V2: u8 = 0x05;

/// Stream tag identifying a Wave-2 parallel-striped large-file bulk stream.
pub const STREAM_TAG_STRIPED_BULK: u8 = 0x06;

/// Maximum metadata header size (64 KiB).
const MAX_META_BYTES: usize = 64 * 1024;

/// Maximum in-memory clipboard payload size accepted over bulk stream (128 MiB).
pub const MAX_CLIPBOARD_BULK_BYTES: u64 = 128 * 1024 * 1024;

/// Chunk size used for streaming raw files and clipboard bytes over QUIC Lane 3.
pub const BULK_CHUNK_BYTES: usize = 512 * 1024;

/// Chunk size used for adaptive LZ4 framed blocks (256 KiB fits comfortably in L2 cache).
const V2_CHUNK_BYTES: usize = 256 * 1024;

/// Strict per-frame decompressed size ceiling guarding against decompression bombs (1 MiB).
const MAX_V2_FRAME_UNCOMPRESSED: usize = 1024 * 1024;

/// Minimum in-memory payload length before running the 8 KiB adaptive LZ4 probe.
const IN_MEMORY_COMPRESS_MIN_BYTES: usize = 4 * 1024;

/// V2 chunk frame flags.
const V2_FLAG_RAW: u8 = 0x00;
const V2_FLAG_LZ4: u8 = 0x01;

/// Minimum file size triggering 4-stream parallel striping (`16 MiB`).
pub const STRIPED_MIN_BYTES: u64 = 16 * 1024 * 1024;

/// Number of concurrent QUIC unidirectional streams per striped large file.
pub const STRIPE_COUNT: u16 = 4;

/// Maximum stripe count accepted from a remote peer.
const MAX_STRIPE_COUNT: u16 = 16;

/// Aligned power-of-two BLAKE3 subtree unit (`1 MiB = 1024 * CHUNK_LEN`) enabling exact parallel
/// full-file BLAKE3 computation across stripes without re-reading from disk.
const BLAKE3_SUBTREE_UNIT: u64 = 1024 * 1024;

/// Bounded pipeline depth for outbound disk-reader -> QUIC writer chunks (4 MiB max in flight).
const FILE_SEND_CHANNEL_DEPTH: usize = 8;

/// Bounded pipeline depth for inbound QUIC reader -> disk-writer chunks.
const FILE_RECV_CHANNEL_DEPTH: usize = 32;

/// Bounded pipeline depth per stripe task (4 stripes * 6 * 512 KiB <= 12 MiB max in flight).
const STRIPE_CHANNEL_DEPTH: usize = 6;

/// Maximum concurrent striped transfers tracked per [`PeerSession`].
const MAX_ACTIVE_STRIPED_TRANSFERS: usize = 16;

/// Inactivity / abandonment TTL for incomplete striped transfers.
const STRIPED_TRANSFER_TTL: Duration = Duration::from_secs(30);

/// Process-local monotonic counter ensuring concurrent `.part` staging files never collide.
static PART_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Process-local monotonic transfer ID generator for striped bulk transfers.
static STRIPED_TRANSFER_SEQ: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Public API types
// ---------------------------------------------------------------------------

/// Handle to an accepted incoming Lane-3 unidirectional bulk stream whose body has not yet been read.
///
/// Spawn a task calling [`IncomingBulkStream::receive`] so large file transfers and small
/// interactive payloads (screenshots, clipboard fetches) execute concurrently without blocking
/// the session's accept loop.
#[derive(Debug)]
pub struct IncomingBulkStream {
    inner: IncomingBulkKind,
    _in_progress: Option<BulkInProgress>,
}

/// Counts one bulk transfer for as long as it lives.
#[derive(Debug)]
pub(crate) struct BulkInProgress(Arc<AtomicUsize>);

impl BulkInProgress {
    pub(crate) fn start(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(count))
    }
}

impl Drop for BulkInProgress {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug)]
enum IncomingBulkKind {
    Single {
        tag: Option<u8>,
        recv: RecvStream,
    },
    Striped {
        transfer_id: u64,
        first_meta: StripedMetaSummary,
        stripe_rx: mpsc::UnboundedReceiver<AcceptedStripe>,
        coordinator: Arc<StripeCoordinator>,
    },
    Error(Option<TransportError>),
}

#[derive(Default, Debug)]
pub struct ShelfDestination {
    pub directory: Option<PathBuf>,
    /// Logical bytes received across all streams, before the final integrity check.
    pub received: Option<Arc<AtomicU64>>,
}

/// Result of inspecting an incoming bulk stream strictly for a matching clipboard payload
/// without touching the local filesystem or allocating beyond `max_bytes`.
#[derive(Debug)]
pub enum ClipboardBulkMatch {
    /// Matched `expected_offer_id` within `max_bytes` and passed BLAKE3 verification.
    Matched { mime_type: String, bytes: Vec<u8> },
    /// Matched `expected_offer_id`, but its declared size exceeds `max_bytes`.
    TooLarge { byte_len: u64 },
    /// Unrelated stream (file, screenshot, striped transfer, or other offer ID) stopped cleanly.
    Ignored,
}

impl IncomingBulkStream {
    pub(crate) fn single_with_tag(tag: u8, recv: RecvStream) -> Self {
        Self {
            inner: IncomingBulkKind::Single {
                tag: Some(tag),
                recv,
            },
            _in_progress: None,
        }
    }

    pub(crate) fn counted(self, count: &Arc<AtomicUsize>) -> Self {
        Self {
            inner: self.inner,
            _in_progress: Some(BulkInProgress::start(count)),
        }
    }

    pub(crate) fn striped(
        transfer_id: u64,
        first_meta: StripedMetaSummary,
        stripe_rx: mpsc::UnboundedReceiver<AcceptedStripe>,
        coordinator: Arc<StripeCoordinator>,
    ) -> Self {
        Self {
            inner: IncomingBulkKind::Striped {
                transfer_id,
                first_meta,
                stripe_rx,
                coordinator,
            },
            _in_progress: None,
        }
    }

    pub(crate) fn from_err(err: TransportError) -> Self {
        Self {
            inner: IncomingBulkKind::Error(Some(err)),
            _in_progress: None,
        }
    }

    pub(crate) fn is_striped(&self) -> bool {
        matches!(self.inner, IncomingBulkKind::Striped { .. })
    }

    /// Reads, verifies (BLAKE3), and materializes the typed bulk payload into `inbox_dir`.
    pub async fn receive(self, inbox_dir: &Path) -> Result<ReceivedBulkPayload, TransportError> {
        self.receive_with_shelf_dir(inbox_dir, |_, _| Ok(ShelfDestination::default()))
            .await
    }

    /// Choose a private destination for an accepted shelf transfer after decoding its header.
    /// Other payloads, including direct writes, continue to use the configured inbox.
    pub async fn receive_with_shelf_dir(
        self,
        inbox_dir: &Path,
        shelf_dir: impl FnOnce(PayloadId, &str) -> Result<ShelfDestination, TransportError>,
    ) -> Result<ReceivedBulkPayload, TransportError> {
        match self.inner {
            IncomingBulkKind::Single { tag, mut recv } => {
                let tag = if let Some(tag) = tag {
                    tag
                } else {
                    let mut byte = [0];
                    recv.read_exact(&mut byte).await?;
                    byte[0]
                };
                read_typed_bulk_with_tag(tag, &mut recv, inbox_dir, shelf_dir).await
            }
            IncomingBulkKind::Striped {
                transfer_id,
                first_meta,
                stripe_rx,
                coordinator,
            } => {
                receive_striped_bulk(
                    transfer_id,
                    first_meta,
                    stripe_rx,
                    coordinator,
                    inbox_dir,
                    shelf_dir,
                )
                .await
            }
            IncomingBulkKind::Error(err) => Err(err.unwrap_or(TransportError::Disconnected)),
        }
    }

    /// Reads an incoming bulk stream strictly if it is a `BulkPayloadKind::Clipboard` stream
    /// matching `expected_offer_id` and `<= max_bytes`, without ever writing to the filesystem or
    /// allocating beyond the caller's byte cap.
    pub async fn receive_clipboard_only(
        self,
        expected_offer_id: PayloadId,
        max_bytes: u64,
    ) -> Result<ClipboardBulkMatch, TransportError> {
        match self.inner {
            IncomingBulkKind::Single { tag, mut recv } => {
                let tag = if let Some(tag) = tag {
                    tag
                } else {
                    let mut byte = [0];
                    recv.read_exact(&mut byte).await?;
                    byte[0]
                };
                read_clipboard_bulk_with_tag(tag, &mut recv, expected_offer_id, max_bytes).await
            }
            IncomingBulkKind::Striped { .. } => Ok(ClipboardBulkMatch::Ignored),
            IncomingBulkKind::Error(err) => Err(err.unwrap_or(TransportError::Disconnected)),
        }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StripedBulkHeader {
    pub(crate) transfer_id: u64,
    pub(crate) kind: BulkPayloadKind,
    pub(crate) stripe_idx: u16,
    pub(crate) stripe_count: u16,
    pub(crate) offset: u64,
    pub(crate) stripe_len: u64,
    pub(crate) total_bytes: u64,
    pub(crate) framed_v2: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct StripedMetaSummary {
    kind: BulkPayloadKind,
    stripe_count: u16,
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
        /// The name the sender announced.
        relative_path: String,
        /// Where the file landed, numbered when that name was already taken.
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

// ---------------------------------------------------------------------------
// Striped bulk receiver coordinator (bounded per-session table with TTL)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct AcceptedStripe {
    pub(crate) header: StripedBulkHeader,
    pub(crate) recv: RecvStream,
}

#[derive(Debug)]
struct StripedEntry {
    tx: mpsc::UnboundedSender<AcceptedStripe>,
    created_at: Instant,
    aborted: bool,
}

#[derive(Debug, Default)]
pub(crate) struct StripeCoordinator {
    entries: StdMutex<HashMap<u64, StripedEntry>>,
}

pub(crate) enum StripeDispatch {
    First(IncomingBulkStream),
    Attached,
    Rejected(TransportError),
}

impl StripeCoordinator {
    fn prune_locked(map: &mut HashMap<u64, StripedEntry>, now: Instant) {
        map.retain(|_, entry| now.saturating_duration_since(entry.created_at) < STRIPED_TRANSFER_TTL);
    }

    pub(crate) fn dispatch(
        self: &Arc<Self>,
        header: StripedBulkHeader,
        mut recv: RecvStream,
    ) -> StripeDispatch {
        if let Err(e) = validate_striped_header(&header) {
            let _ = recv.stop(VarInt::from_u32(0));
            return StripeDispatch::Rejected(e);
        }

        let Ok(mut map) = self.entries.lock() else {
            let _ = recv.stop(VarInt::from_u32(0));
            return StripeDispatch::Rejected(TransportError::Handshake(
                "stripe coordinator lock poisoned".to_owned(),
            ));
        };
        let now = Instant::now();
        Self::prune_locked(&mut map, now);

        if let Some(entry) = map.get(&header.transfer_id) {
            if entry.aborted || entry.tx.send(AcceptedStripe { header, recv }).is_err() {
                // Already aborted/completed; stop stream silently without emitting duplicate error.
                return StripeDispatch::Attached;
            }
            return StripeDispatch::Attached;
        }

        if map.len() >= MAX_ACTIVE_STRIPED_TRANSFERS {
            // Reclaim aborted tombstones first before enforcing the hard concurrent cap.
            map.retain(|_, entry| !entry.aborted);
            if map.len() >= MAX_ACTIVE_STRIPED_TRANSFERS {
                let _ = recv.stop(VarInt::from_u32(0));
                return StripeDispatch::Rejected(TransportError::Handshake(
                    "too many concurrent striped bulk transfers".to_owned(),
                ));
            }
        }

        let transfer_id = header.transfer_id;
        let first_meta = StripedMetaSummary {
            kind: header.kind.clone(),
            stripe_count: header.stripe_count,
            total_bytes: header.total_bytes,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(AcceptedStripe { header, recv });
        map.insert(
            transfer_id,
            StripedEntry {
                tx,
                created_at: now,
                aborted: false,
            },
        );
        StripeDispatch::First(IncomingBulkStream::striped(
            transfer_id,
            first_meta,
            rx,
            Arc::clone(self),
        ))
    }

    fn mark_aborted(&self, transfer_id: u64) {
        if let Ok(mut map) = self.entries.lock()
            && let Some(entry) = map.get_mut(&transfer_id)
        {
            entry.aborted = true;
        }
    }

    fn remove(&self, transfer_id: u64) {
        if let Ok(mut map) = self.entries.lock() {
            map.remove(&transfer_id);
        }
    }

    /// Wakes all in-flight striped receivers immediately when the underlying QUIC connection dies.
    pub(crate) fn abort_all(&self) {
        if let Ok(mut map) = self.entries.lock() {
            map.clear();
        }
    }
}

struct StripeGuard {
    coordinator: Arc<StripeCoordinator>,
    transfer_id: u64,
    completed: bool,
}

impl Drop for StripeGuard {
    fn drop(&mut self) {
        if self.completed {
            self.coordinator.remove(self.transfer_id);
        } else {
            self.coordinator.mark_aborted(self.transfer_id);
        }
    }
}

// ---------------------------------------------------------------------------
// Outbound in-memory bulk (Clipboard & Screenshot) with adaptive LZ4 V2
// ---------------------------------------------------------------------------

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

    // Adaptive entropy bypass: skip compression probe for tiny payloads or incompressible data
    // (such as already-compressed PNG screenshots) to keep <0.5% overhead.
    let use_v2_lz4 =
        bytes.len() >= IN_MEMORY_COMPRESS_MIN_BYTES && is_compressible_probe(bytes);

    let hash = if use_v2_lz4 {
        write_typed_header_with_tag(send, STREAM_TAG_TYPED_BULK_V2, &header).await?;
        let mut hasher = blake3::Hasher::new();
        for chunk in bytes.chunks(V2_CHUNK_BYTES) {
            hasher.update(chunk);
            write_v2_chunk(send, chunk, true).await?;
        }
        let hash = hasher.finalize();
        send.write_all(hash.as_bytes()).await?;
        hash
    } else if bytes.len() <= BULK_CHUNK_BYTES {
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
        write_typed_header_with_tag(send, STREAM_TAG_TYPED_BULK, &header).await?;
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

// ---------------------------------------------------------------------------
// Outbound single-stream files (< 16 MiB) with adaptive LZ4 V2
// ---------------------------------------------------------------------------

/// Streams a file from disk over a low-priority QUIC stream with adaptive LZ4 compression
/// and pipelined disk I/O + BLAKE3 hashing.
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
/// pipelining disk reads + adaptive LZ4 + BLAKE3 hashing concurrently with QUIC transmission.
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

struct FilePipelineMeta {
    total_bytes: u64,
    use_v2_lz4: bool,
}

#[allow(clippy::too_many_lines)]
fn spawn_file_reader_pipeline(
    path_owned: PathBuf,
    meta_tx: oneshot::Sender<std::io::Result<FilePipelineMeta>>,
    chunk_tx: mpsc::Sender<std::io::Result<Bytes>>,
) -> tokio::task::JoinHandle<std::io::Result<(u64, blake3::Hash)>> {
    tokio::task::spawn_blocking(move || -> std::io::Result<(u64, blake3::Hash)> {
        let mut file = match File::open(&path_owned) {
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

        // Read leading probe chunk once to decide V2 LZ4 vs raw bypass without re-reading disk.
        let mut first_buf = vec![0u8; V2_CHUNK_BYTES.min(total_bytes as usize)];
        let first_filled = read_chunk_loop(&mut file, &mut first_buf)?;
        first_buf.truncate(first_filled);
        let use_v2_lz4 =
            total_bytes >= IN_MEMORY_COMPRESS_MIN_BYTES as u64 && is_compressible_probe(&first_buf);

        if meta_tx
            .send(Ok(FilePipelineMeta {
                total_bytes,
                use_v2_lz4,
            }))
            .is_err()
        {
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
        let read_size = if use_v2_lz4 {
            V2_CHUNK_BYTES
        } else {
            BULK_CHUNK_BYTES
        };

        let mut pending_first = (!first_buf.is_empty()).then_some(first_buf);

        loop {
            let raw_buf = if let Some(first) = pending_first.take() {
                first
            } else {
                let mut buf = vec![0u8; read_size];
                let filled = match read_chunk_loop(&mut file, &mut buf) {
                    Ok(n) => n,
                    Err(e) => {
                        let _ = chunk_tx.blocking_send(Err(e));
                        drop(parallel_hasher);
                        return Ok((sent, blake3::Hasher::new().finalize()));
                    }
                };
                if filled == 0 {
                    break;
                }
                buf.truncate(filled);
                buf
            };

            sent += raw_buf.len() as u64;
            let raw_bytes = Bytes::from(raw_buf);

            // Feed uncompressed bytes to BLAKE3 hasher.
            if let Some((ref htx, _)) = parallel_hasher {
                if htx.blocking_send(raw_bytes.clone()).is_err() {
                    break;
                }
            } else if let Some(ref mut hasher) = inline_hasher {
                hasher.update(&raw_bytes);
            }

            let wire_bytes = if use_v2_lz4 {
                encode_v2_chunk_bytes(&raw_bytes)
            } else {
                raw_bytes
            };

            if chunk_tx.blocking_send(Ok(wire_bytes)).is_err() {
                break;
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
    let (meta_tx, meta_rx) = oneshot::channel::<std::io::Result<FilePipelineMeta>>();
    let (chunk_tx, mut chunk_rx) = mpsc::channel::<std::io::Result<Bytes>>(FILE_SEND_CHANNEL_DEPTH);
    let reader_task = spawn_file_reader_pipeline(source_path.to_path_buf(), meta_tx, chunk_tx);

    let meta = meta_rx
        .await
        .map_err(|_| {
            TransportError::Handshake("file reader task exited before metadata".to_owned())
        })??;

    let tag = if meta.use_v2_lz4 {
        STREAM_TAG_TYPED_BULK_V2
    } else {
        STREAM_TAG_TYPED_BULK
    };
    write_typed_header_with_tag(
        send,
        tag,
        &BulkPayloadHeader {
            kind,
            total_bytes: meta.total_bytes,
        },
    )
    .await?;

    while let Some(chunk_res) = chunk_rx.recv().await {
        let chunk = chunk_res?;
        send.write_chunk(chunk).await?;
    }

    let (sent, hash) = reader_task
        .await
        .map_err(|e| TransportError::Handshake(format!("file reader task join failed: {e}")))??;

    if sent != meta.total_bytes {
        return Err(TransportError::Handshake(format!(
            "source file size changed mid-transfer: expected {}, sent {sent}",
            meta.total_bytes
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

// ---------------------------------------------------------------------------
// Outbound 4-stream parallel striping (>= 16 MiB) with parallel BLAKE3 + adaptive LZ4
// ---------------------------------------------------------------------------

/// Probes the leading 8 KiB of `source_path` once and returns `(is_compressible, opened_file)`.
pub(crate) async fn probe_file_compressible(
    source_path: &Path,
    total_bytes: u64,
) -> Result<(bool, Arc<File>), TransportError> {
    let probe_path = source_path.to_path_buf();
    let res = tokio::task::spawn_blocking(move || -> std::io::Result<(bool, Arc<File>)> {
        let file = File::open(&probe_path)?;
        let probe_len = (total_bytes as usize).min(ADAPTIVE_PROBE_BYTES);
        let mut probe = vec![0u8; probe_len];
        read_exact_at(&file, &mut probe, 0)?;
        let compressible = is_compressible_probe(&probe);
        Ok((compressible, Arc::new(file)))
    })
    .await
    .map_err(|e| TransportError::Handshake(format!("striped probe join failed: {e}")))??;
    Ok(res)
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn write_striped_file_bulk_multi(
    conns: &[Connection],
    stream_priority: i32,
    kind: BulkPayloadKind,
    source_path: &Path,
    total_bytes: u64,
    framed_v2: bool,
    shared_file: Arc<File>,
) -> Result<SentBulkSummary, TransportError> {
    let started = Instant::now();
    let Some(first_conn) = conns.first() else {
        return Err(TransportError::Disconnected);
    };
    let ranges = compute_stripe_ranges(total_bytes, STRIPE_COUNT);
    let stripe_count = ranges.len() as u16;
    if stripe_count < 2 {
        let mut send = first_conn.open_uni().await?;
        let _ = send.set_priority(stream_priority);
        return write_file_bulk_pipelined(&mut send, kind, source_path).await;
    }

    let transfer_id = next_transfer_id();
    let mut streams = Vec::with_capacity(ranges.len());
    for idx in 0..ranges.len() {
        let send = conns[idx % conns.len()].open_uni().await?;
        let _ = send.set_priority(stream_priority);
        streams.push(send);
    }

    // Stripes 1..N send their subtree CVs to Stripe 0 so Stripe 0 merges and appends the exact
    // 32-byte full-file BLAKE3 hash without re-reading the file or opening an extra stream.
    let mut cv_senders: Vec<Option<oneshot::Sender<Vec<ChainingValue>>>> =
        Vec::with_capacity(ranges.len());
    let mut cv_receivers: Vec<oneshot::Receiver<Vec<ChainingValue>>> =
        Vec::with_capacity(ranges.len().saturating_sub(1));
    cv_senders.push(None);
    for _ in 1..ranges.len() {
        let (tx, rx) = oneshot::channel();
        cv_senders.push(Some(tx));
        cv_receivers.push(rx);
    }
    let mut stripe0_receivers = Some(cv_receivers);

    let mut tasks = JoinSet::new();
    for (idx, ((offset, stripe_len), mut send)) in
        ranges.into_iter().zip(streams).enumerate()
    {
        let stripe_idx = idx as u16;
        let header = StripedBulkHeader {
            transfer_id,
            kind: kind.clone(),
            stripe_idx,
            stripe_count,
            offset,
            stripe_len,
            total_bytes,
            framed_v2,
        };
        let file = Arc::clone(&shared_file);
        let path_owned = source_path.to_path_buf();
        let cv_tx = cv_senders[idx].take();
        let rx_list = if idx == 0 {
            stripe0_receivers.take()
        } else {
            None
        };

        tasks.spawn(async move {
            send_one_stripe(
                &mut send,
                header,
                file,
                path_owned,
                cv_tx,
                rx_list,
            )
            .await
        });
    }

    let mut full_hash: Option<blake3::Hash> = None;
    let mut first_err: Option<TransportError> = None;
    while let Some(res) = tasks.join_next().await {
        match res {
            Ok(Ok(maybe_hash)) => {
                if let Some(h) = maybe_hash {
                    full_hash = Some(h);
                }
            }
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
                tasks.abort_all();
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(TransportError::Handshake(format!(
                        "striped sender task failed: {e}"
                    )));
                }
                tasks.abort_all();
            }
        }
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    let hash = full_hash.ok_or_else(|| {
        TransportError::Handshake("striped sender completed without full BLAKE3 hash".to_owned())
    })?;

    Ok(SentBulkSummary {
        bytes_transferred: total_bytes,
        blake3_hex: hash.to_hex().to_string(),
        elapsed: started.elapsed(),
    })
}

async fn send_one_stripe(
    send: &mut SendStream,
    header: StripedBulkHeader,
    file: Arc<File>,
    path_owned: PathBuf,
    cv_tx: Option<oneshot::Sender<Vec<ChainingValue>>>,
    stripe0_receivers: Option<Vec<oneshot::Receiver<Vec<ChainingValue>>>>,
) -> Result<Option<blake3::Hash>, TransportError> {
    let offset = header.offset;
    let stripe_len = header.stripe_len;
    let framed_v2 = header.framed_v2;

    write_striped_header(send, &header).await?;

    let (chunk_tx, mut chunk_rx) = mpsc::channel::<std::io::Result<Bytes>>(STRIPE_CHANNEL_DEPTH);
    let reader_task = tokio::task::spawn_blocking(
        move || -> std::io::Result<(Vec<ChainingValue>, [u8; 32])> {
            #[cfg(windows)]
            let local_file = File::open(&path_owned)?;
            #[cfg(windows)]
            let reader_file = &local_file;
            #[cfg(not(windows))]
            let reader_file = file.as_ref();
            let _ = (&file, &path_owned);

            let read_chunk_size = if framed_v2 {
                V2_CHUNK_BYTES
            } else {
                BULK_CHUNK_BYTES
            };
            let mut hasher = SubtreeHasher::new(offset);
            let mut remaining = stripe_len;
            let mut cur_offset = offset;
            let mut raw_buf = if framed_v2 {
                vec![0u8; read_chunk_size]
            } else {
                Vec::new()
            };

            while remaining > 0 {
                let to_read = (remaining as usize).min(read_chunk_size);
                if framed_v2 {
                    let slice = &mut raw_buf[..to_read];
                    if let Err(e) = read_exact_at(reader_file, slice, cur_offset) {
                        let _ = chunk_tx.blocking_send(Err(e));
                        return Err(std::io::Error::other("stripe read failed"));
                    }
                    hasher.update(slice);
                    let wire = encode_v2_chunk_bytes(slice);
                    if chunk_tx.blocking_send(Ok(wire)).is_err() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "stripe sender stream closed",
                        ));
                    }
                } else {
                    let mut buf = vec![0u8; to_read];
                    if let Err(e) = read_exact_at(reader_file, &mut buf, cur_offset) {
                        let _ = chunk_tx.blocking_send(Err(e));
                        return Err(std::io::Error::other("stripe read failed"));
                    }
                    hasher.update(&buf);
                    if chunk_tx.blocking_send(Ok(Bytes::from(buf))).is_err() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "stripe sender stream closed",
                        ));
                    }
                }
                cur_offset += to_read as u64;
                remaining -= to_read as u64;
            }
            Ok(hasher.finish())
        },
    );

    while let Some(chunk_res) = chunk_rx.recv().await {
        let chunk = chunk_res?;
        send.write_chunk(chunk).await?;
    }

    let (cvs, stripe_commitment) = reader_task
        .await
        .map_err(|e| TransportError::Handshake(format!("stripe reader join failed: {e}")))??;

    // Write 32-byte per-stripe BLAKE3 commitment.
    send.write_all(&stripe_commitment).await?;

    let full_hash = if let Some(receivers) = stripe0_receivers {
        let mut all_cvs = cvs;
        for rx in receivers {
            let other_cvs = rx.await.map_err(|_| {
                TransportError::Handshake("peer stripe exited before delivering BLAKE3 CVs".to_owned())
            })?;
            all_cvs.extend(other_cvs);
        }
        let merged = merge_cvs_to_root(&all_cvs);
        send.write_all(merged.as_bytes()).await?;
        Some(merged)
    } else {
        if let Some(tx) = cv_tx {
            let _ = tx.send(cvs);
        }
        None
    };

    send.finish()
        .map_err(|e| TransportError::Handshake(e.to_string()))?;
    Ok(full_hash)
}

// ---------------------------------------------------------------------------
// Inbound single-stream bulk (legacy 0x03 and adaptive LZ4 V2 0x05)
// ---------------------------------------------------------------------------

/// Receives a typed bulk stream (clipboard bytes in RAM, screenshot, or shelf/direct file
/// atomically saved into `inbox_dir`) supporting both legacy `0x03` and V2 adaptive LZ4 `0x05`,
/// verifying its trailing 32-byte uncompressed BLAKE3 hash before returning.
pub async fn read_typed_bulk(
    recv: &mut RecvStream,
    inbox_dir: &Path,
) -> Result<ReceivedBulkPayload, TransportError> {
    let mut tag = [0u8; 1];
    recv.read_exact(&mut tag).await?;
    read_typed_bulk_with_tag(tag[0], recv, inbox_dir, |_, _| Ok(ShelfDestination::default())).await
}

/// Reads a single-stream typed bulk header and only materializes the body in RAM if it is a
/// matching `BulkPayloadKind::Clipboard` within `max_bytes`. All other payload kinds (including
/// `ShelfFile` / `DirectFile`) are stopped immediately without touching the filesystem.
async fn read_clipboard_bulk_with_tag(
    tag: u8,
    recv: &mut RecvStream,
    expected_offer_id: PayloadId,
    max_bytes: u64,
) -> Result<ClipboardBulkMatch, TransportError> {
    let framed_v2 = match tag {
        STREAM_TAG_TYPED_BULK => false,
        STREAM_TAG_TYPED_BULK_V2 => true,
        _ => {
            let _ = recv.stop(0u32.into());
            return Ok(ClipboardBulkMatch::Ignored);
        }
    };

    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let meta_len = u32::from_be_bytes(len_buf) as usize;
    if meta_len > MAX_META_BYTES {
        let _ = recv.stop(0u32.into());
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
        } if offer_id == expected_offer_id => {
            let cap = max_bytes.min(MAX_CLIPBOARD_BULK_BYTES);
            if header.total_bytes > cap {
                let _ = recv.stop(0u32.into());
                return Ok(ClipboardBulkMatch::TooLarge {
                    byte_len: header.total_bytes,
                });
            }
            let data = read_in_memory_body(recv, header.total_bytes, framed_v2).await?;
            let actual = blake3::hash(&data);
            verify_trailing_hash(recv, &actual).await?;
            Ok(ClipboardBulkMatch::Matched {
                mime_type,
                bytes: data,
            })
        }
        _ => {
            let _ = recv.stop(0u32.into());
            Ok(ClipboardBulkMatch::Ignored)
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn read_typed_bulk_with_tag(
    tag: u8,
    recv: &mut RecvStream,
    inbox_dir: &Path,
    shelf_dir: impl FnOnce(PayloadId, &str) -> Result<ShelfDestination, TransportError>,
) -> Result<ReceivedBulkPayload, TransportError> {
    let started = Instant::now();
    let framed_v2 = match tag {
        STREAM_TAG_TYPED_BULK => false,
        STREAM_TAG_TYPED_BULK_V2 => true,
        other => {
            return Err(TransportError::Handshake(format!(
                "expected typed bulk tag {STREAM_TAG_TYPED_BULK:#x} or {STREAM_TAG_TYPED_BULK_V2:#x}, got {other:#x}"
            )));
        }
    };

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
            let data = read_in_memory_body(recv, header.total_bytes, framed_v2).await?;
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
            let dir = shelf_dir(payload_id, &relative_path)?;
            let (final_path, tmp_path) = prepare_shelf_paths(
                dir.directory.as_deref().unwrap_or(inbox_dir),
                payload_id,
                &relative_path,
            )
            .await?;
            let write_res =
                stream_to_temp_file(recv, &tmp_path, header.total_bytes, framed_v2, dir.received.as_deref()).await;
            let actual_hash = match write_res {
                Ok(h) => h,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return Err(e);
                }
            };
            let saved_path = storage::move_to_free_name_async(&tmp_path, &final_path).await?;
            Ok(ReceivedBulkPayload::ShelfFile {
                payload_id,
                relative_path,
                saved_path,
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
            let data = read_in_memory_body(recv, header.total_bytes, framed_v2).await?;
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
            let staged_path = prepare_direct_staging_path(inbox_dir, request_id).await?;
            let write_res =
                stream_to_temp_file(recv, &staged_path, header.total_bytes, framed_v2, None).await;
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

async fn read_in_memory_body(
    recv: &mut RecvStream,
    total_bytes: u64,
    framed_v2: bool,
) -> Result<Vec<u8>, TransportError> {
    if !framed_v2 {
        let mut data = vec![0u8; total_bytes as usize];
        recv.read_exact(&mut data).await?;
        return Ok(data);
    }

    let mut out = Vec::with_capacity(total_bytes as usize);
    let mut remaining = total_bytes;
    let mut wire_buf = Vec::new();
    while remaining > 0 {
        let (flags, uncompressed_len, wire_len) = read_v2_frame_header(recv, remaining).await?;
        if flags == V2_FLAG_RAW {
            let start = out.len();
            out.resize(start + wire_len, 0);
            recv.read_exact(&mut out[start..start + wire_len]).await?;
        } else {
            wire_buf.resize(wire_len, 0);
            recv.read_exact(&mut wire_buf).await?;
            let produced = decompress_block_into(&wire_buf, &mut out, uncompressed_len)?;
            if produced != uncompressed_len {
                return Err(TransportError::Handshake(format!(
                    "LZ4 frame length mismatch: expected {uncompressed_len}, got {produced}"
                )));
            }
        }
        remaining -= uncompressed_len as u64;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Inbound 4-stream parallel striped file receiver
// ---------------------------------------------------------------------------

pub(crate) async fn read_striped_header(
    recv: &mut RecvStream,
) -> Result<StripedBulkHeader, TransportError> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let meta_len = u32::from_be_bytes(len_buf) as usize;
    if meta_len > MAX_META_BYTES {
        return Err(TransportError::Handshake(format!(
            "striped bulk header {meta_len} exceeds {MAX_META_BYTES}"
        )));
    }
    let mut meta_bytes = vec![0u8; meta_len];
    recv.read_exact(&mut meta_bytes).await?;
    Ok(decode_frame(&meta_bytes)?)
}

fn validate_striped_header(header: &StripedBulkHeader) -> Result<(), TransportError> {
    if header.stripe_count < 2 || header.stripe_count > MAX_STRIPE_COUNT {
        return Err(TransportError::Handshake(format!(
            "invalid stripe_count {} (expected 2..={MAX_STRIPE_COUNT})",
            header.stripe_count
        )));
    }
    if header.stripe_idx >= header.stripe_count {
        return Err(TransportError::Handshake(format!(
            "invalid stripe_idx {} for stripe_count {}",
            header.stripe_idx, header.stripe_count
        )));
    }
    if header.total_bytes == 0 || header.stripe_len == 0 {
        return Err(TransportError::Handshake(
            "striped bulk transfer must have non-zero total_bytes and stripe_len".to_owned(),
        ));
    }
    if !header.offset.is_multiple_of(BLAKE3_SUBTREE_UNIT) {
        return Err(TransportError::Handshake(format!(
            "striped offset {} is not aligned to {BLAKE3_SUBTREE_UNIT} byte subtree boundary",
            header.offset
        )));
    }
    let end = header.offset.checked_add(header.stripe_len).ok_or_else(|| {
        TransportError::Handshake("striped offset + stripe_len overflow".to_owned())
    })?;
    if end > header.total_bytes {
        return Err(TransportError::Handshake(format!(
            "stripe range {}..{end} exceeds total_bytes {}",
            header.offset, header.total_bytes
        )));
    }
    // Non-final stripes must be exact multiples of `BLAKE3_SUBTREE_UNIT` for tree alignment.
    if end < header.total_bytes && !header.stripe_len.is_multiple_of(BLAKE3_SUBTREE_UNIT) {
        return Err(TransportError::Handshake(format!(
            "non-final stripe_len {} is not aligned to {BLAKE3_SUBTREE_UNIT}",
            header.stripe_len
        )));
    }
    if !matches!(
        header.kind,
        BulkPayloadKind::ShelfFile { .. } | BulkPayloadKind::DirectFile { .. }
    ) {
        return Err(TransportError::Handshake(
            "striped bulk transfer only supports ShelfFile or DirectFile".to_owned(),
        ));
    }
    Ok(())
}

struct CompletedStripe {
    stripe_idx: u16,
    offset: u64,
    stripe_len: u64,
    cvs: Vec<ChainingValue>,
    expected_full_hash: Option<[u8; 32]>,
}

#[allow(clippy::too_many_lines)]
async fn receive_striped_bulk(
    transfer_id: u64,
    meta: StripedMetaSummary,
    mut stripe_rx: mpsc::UnboundedReceiver<AcceptedStripe>,
    coordinator: Arc<StripeCoordinator>,
    inbox_dir: &Path,
    shelf_dir: impl FnOnce(PayloadId, &str) -> Result<ShelfDestination, TransportError>,
) -> Result<ReceivedBulkPayload, TransportError> {
    let started = Instant::now();
    let mut guard = StripeGuard {
        coordinator,
        transfer_id,
        completed: false,
    };

    let (final_shelf_path, tmp_path, received) = match &meta.kind {
        BulkPayloadKind::ShelfFile {
            payload_id,
            relative_path,
        } => {
            let dir = shelf_dir(*payload_id, relative_path)?;
            let (final_path, part_path) = prepare_shelf_paths(
                dir.directory.as_deref().unwrap_or(inbox_dir),
                *payload_id,
                relative_path,
            )
            .await?;
            (Some(final_path), part_path, dir.received)
        }
        BulkPayloadKind::DirectFile { request_id, .. } => {
            let staged = prepare_direct_staging_path(inbox_dir, *request_id).await?;
            (None, staged, None)
        }
        _ => {
            return Err(TransportError::Handshake(
                "striped bulk transfer only supports ShelfFile or DirectFile".to_owned(),
            ));
        }
    };

    // Pre-create and pre-size the `.part` file once so all 4 stripes write disjoint ranges concurrently.
    let prealloc_path = tmp_path.clone();
    let total_bytes = meta.total_bytes;
    let shared_file = match tokio::task::spawn_blocking(move || -> std::io::Result<Arc<File>> {
        let file = File::create(&prealloc_path)?;
        file.set_len(total_bytes)?;
        Ok(Arc::new(file))
    })
    .await
    {
        Ok(Ok(f)) => f,
        Ok(Err(e)) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(e.into());
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(TransportError::Handshake(format!(
                "prealloc join failed: {e}"
            )));
        }
    };

    let stripe_count_usize = usize::from(meta.stripe_count);
    let mut seen = vec![false; stripe_count_usize];
    let mut launched = 0usize;
    let mut completed: Vec<CompletedStripe> = Vec::with_capacity(stripe_count_usize);
    let mut tasks: JoinSet<Result<CompletedStripe, TransportError>> = JoinSet::new();

    let run_result: Result<(), TransportError> = async {
        while completed.len() < stripe_count_usize {
            if launched < stripe_count_usize {
                tokio::select! {
                    maybe_stripe = timeout(STRIPED_TRANSFER_TTL, stripe_rx.recv()) => {
                        let accepted = match maybe_stripe {
                            Ok(Some(s)) => s,
                            Ok(None) => {
                                return Err(TransportError::Disconnected);
                            }
                            Err(_) => {
                                return Err(TransportError::Handshake(
                                    "striped bulk transfer timed out waiting for peer stripes".to_owned()
                                ));
                            }
                        };
                        if accepted.header.kind != meta.kind
                            || accepted.header.total_bytes != meta.total_bytes
                            || accepted.header.stripe_count != meta.stripe_count
                        {
                            return Err(TransportError::Handshake(
                                "mismatched metadata across striped bulk streams".to_owned(),
                            ));
                        }
                        let idx = usize::from(accepted.header.stripe_idx);
                        if seen[idx] {
                            return Err(TransportError::Handshake(format!(
                                "duplicate stripe_idx {idx} in striped bulk transfer"
                            )));
                        }
                        seen[idx] = true;
                        launched += 1;

                        let file_clone = Arc::clone(&shared_file);
                        let path_clone = tmp_path.clone();
                        let received = received.clone();
                        tasks.spawn(async move {
                            receive_one_stripe(accepted, file_clone, path_clone, received.as_deref()).await
                        });
                    }
                    Some(join_res) = tasks.join_next(), if !tasks.is_empty() => {
                        let done = join_res.map_err(|e| {
                            TransportError::Handshake(format!("stripe receiver task panicked: {e}"))
                        })??;
                        completed.push(done);
                    }
                }
            } else {
                let join_res = tasks.join_next().await.ok_or_else(|| {
                    TransportError::Handshake("striped tasks exhausted early".to_owned())
                })?;
                let done = join_res.map_err(|e| {
                    TransportError::Handshake(format!("stripe receiver task panicked: {e}"))
                })??;
                completed.push(done);
            }
        }
        Ok(())
    }
    .await;

    if let Err(err) = run_result {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        drop(shared_file);
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }

    // Close the shared file handle before renaming (mandatory on Windows).
    drop(shared_file);

    // Verify exact contiguous partition [0..total_bytes) with zero gaps or overlaps.
    completed.sort_by_key(|s| s.offset);
    let mut cursor = 0u64;
    let mut all_cvs: Vec<ChainingValue> = Vec::new();
    let mut expected_full_hash: Option<[u8; 32]> = None;
    for stripe in &completed {
        if stripe.offset != cursor {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(TransportError::Handshake(format!(
                "striped partition gap/overlap: expected offset {cursor}, got {}",
                stripe.offset
            )));
        }
        cursor += stripe.stripe_len;
        all_cvs.extend_from_slice(&stripe.cvs);
        if stripe.stripe_idx == 0 {
            expected_full_hash = stripe.expected_full_hash;
        }
    }
    if cursor != meta.total_bytes {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(TransportError::Handshake(format!(
            "striped partition incomplete: expected {}, covered {cursor}",
            meta.total_bytes
        )));
    }
    let expected_full = expected_full_hash.ok_or_else(|| {
        TransportError::Handshake("stripe 0 missing full-file BLAKE3 trailer".to_owned())
    })?;
    if all_cvs.len() < 2 {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(TransportError::Handshake(
            "striped bulk transfer produced fewer than 2 BLAKE3 subtrees".to_owned(),
        ));
    }
    let actual_full = merge_cvs_to_root(&all_cvs);
    if actual_full.as_bytes() != &expected_full {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(TransportError::Handshake(
            "BLAKE3 full-file integrity check failed on striped bulk transfer".to_owned(),
        ));
    }

    guard.completed = true;
    let blake3_hex = actual_full.to_hex().to_string();

    match meta.kind {
        BulkPayloadKind::ShelfFile {
            payload_id,
            relative_path,
        } => {
            let final_path = final_shelf_path.ok_or_else(|| {
                TransportError::Handshake("missing shelf destination path".to_owned())
            })?;
            let saved_path = storage::move_to_free_name_async(&tmp_path, &final_path).await?;
            Ok(ReceivedBulkPayload::ShelfFile {
                payload_id,
                relative_path,
                saved_path,
                bytes_transferred: meta.total_bytes,
                blake3_hex,
                elapsed: started.elapsed(),
            })
        }
        BulkPayloadKind::DirectFile {
            request_id,
            target_path,
            overwrite,
            is_pull_reply,
        } => Ok(ReceivedBulkPayload::DirectFile {
            request_id,
            target_path,
            overwrite,
            is_pull_reply,
            staged_path: tmp_path,
            bytes_transferred: meta.total_bytes,
            blake3_hex,
            elapsed: started.elapsed(),
        }),
        _ => Err(TransportError::Handshake(
            "unexpected striped bulk payload kind".to_owned(),
        )),
    }
}

enum StripeWireChunk {
    Raw(Bytes),
    V2 {
        flags: u8,
        uncompressed_len: usize,
        payload: Vec<u8>,
    },
}

#[allow(clippy::too_many_lines)]
async fn receive_one_stripe(
    mut accepted: AcceptedStripe,
    shared_file: Arc<File>,
    tmp_path: PathBuf,
    received: Option<&AtomicU64>,
) -> Result<CompletedStripe, TransportError> {
    let header = accepted.header;
    let recv = &mut accepted.recv;
    let offset = header.offset;
    let stripe_len = header.stripe_len;
    let framed_v2 = header.framed_v2;

    let (chunk_tx, mut chunk_rx) = mpsc::channel::<StripeWireChunk>(STRIPE_CHANNEL_DEPTH * 2);
    let writer_task = tokio::task::spawn_blocking(
        move || -> Result<(Vec<ChainingValue>, [u8; 32]), TransportError> {
            #[cfg(windows)]
            let local_file = std::fs::OpenOptions::new().write(true).open(&tmp_path)?;
            #[cfg(windows)]
            let writer_file = &local_file;
            #[cfg(not(windows))]
            let writer_file = shared_file.as_ref();
            let _ = (&shared_file, &tmp_path);

            let mut hasher = SubtreeHasher::new(offset);
            let mut write_offset = offset;
            // Coalesce small QUIC read chunks into 256 KiB pwrite syscalls for raw streams.
            let mut coalesce = if framed_v2 {
                Vec::new()
            } else {
                Vec::with_capacity(V2_CHUNK_BYTES)
            };
            let mut decomp_buf = if framed_v2 {
                Vec::with_capacity(V2_CHUNK_BYTES)
            } else {
                Vec::new()
            };

            while let Some(item) = chunk_rx.blocking_recv() {
                match item {
                    StripeWireChunk::Raw(bytes) => {
                        hasher.update(&bytes);
                        if coalesce.is_empty() && bytes.len() >= V2_CHUNK_BYTES {
                            write_all_at(writer_file, &bytes, write_offset)?;
                            write_offset += bytes.len() as u64;
                        } else {
                            if coalesce.len() + bytes.len() > V2_CHUNK_BYTES && !coalesce.is_empty()
                            {
                                write_all_at(writer_file, &coalesce, write_offset)?;
                                write_offset += coalesce.len() as u64;
                                coalesce.clear();
                            }
                            if bytes.len() >= V2_CHUNK_BYTES {
                                write_all_at(writer_file, &bytes, write_offset)?;
                                write_offset += bytes.len() as u64;
                            } else {
                                coalesce.extend_from_slice(&bytes);
                            }
                        }
                    }
                    StripeWireChunk::V2 {
                        flags,
                        uncompressed_len,
                        payload,
                    } => {
                        let plain: &[u8] = if flags == V2_FLAG_RAW {
                            &payload
                        } else {
                            decomp_buf.clear();
                            let produced =
                                decompress_block_into(&payload, &mut decomp_buf, uncompressed_len)?;
                            if produced != uncompressed_len {
                                return Err(TransportError::Handshake(format!(
                                    "striped LZ4 frame length mismatch: expected {uncompressed_len}, got {produced}"
                                )));
                            }
                            &decomp_buf
                        };
                        hasher.update(plain);
                        write_all_at(writer_file, plain, write_offset)?;
                        write_offset += plain.len() as u64;
                    }
                }
            }

            if !coalesce.is_empty() {
                write_all_at(writer_file, &coalesce, write_offset)?;
                write_offset += coalesce.len() as u64;
            }
            if write_offset != offset + stripe_len {
                return Err(TransportError::Handshake(format!(
                    "striped writer byte count mismatch: expected {stripe_len}, wrote {}",
                    write_offset - offset
                )));
            }
            Ok(hasher.finish())
        },
    );

    let mut remaining = stripe_len;
    let mut pipe_failed = false;
    if framed_v2 {
        while remaining > 0 {
            let (flags, uncompressed_len, wire_len) = match read_v2_frame_header(recv, remaining).await
            {
                Ok(h) => h,
                Err(e) => {
                    drop(chunk_tx);
                    let _ = writer_task.await;
                    return Err(e);
                }
            };
            let mut payload = vec![0u8; wire_len];
            if let Err(e) = recv.read_exact(&mut payload).await {
                drop(chunk_tx);
                let _ = writer_task.await;
                return Err(TransportError::ReadExact(e));
            }
            remaining -= uncompressed_len as u64;
            if let Some(bytes) = received { bytes.fetch_add(uncompressed_len as u64, Ordering::Relaxed); }
            if chunk_tx
                .send(StripeWireChunk::V2 {
                    flags,
                    uncompressed_len,
                    payload,
                })
                .await
                .is_err()
            {
                pipe_failed = true;
                break;
            }
        }
    } else {
        while remaining > 0 {
            let to_read = usize::try_from(remaining)
                .unwrap_or(BULK_CHUNK_BYTES)
                .min(BULK_CHUNK_BYTES);
            let chunk = match recv.read_chunk(to_read, true).await {
                Ok(Some(c)) => c,
                Ok(None) => {
                    drop(chunk_tx);
                    let _ = writer_task.await;
                    return Err(TransportError::Handshake(format!(
                        "striped bulk stream truncated with {remaining} bytes remaining"
                    )));
                }
                Err(e) => {
                    drop(chunk_tx);
                    let _ = writer_task.await;
                    return Err(map_read_error(e));
                }
            };
            remaining -= chunk.bytes.len() as u64;
            if let Some(bytes) = received { bytes.fetch_add(chunk.bytes.len() as u64, Ordering::Relaxed); }
            if chunk_tx.send(StripeWireChunk::Raw(chunk.bytes)).await.is_err() {
                pipe_failed = true;
                break;
            }
        }
    }
    drop(chunk_tx);

    if pipe_failed {
        let writer_res = writer_task
            .await
            .map_err(|e| TransportError::Handshake(format!("stripe writer join failed: {e}")))?;
        writer_res?;
        return Err(TransportError::Handshake(
            "stripe writer exited before stream completed".to_owned(),
        ));
    }

    // Read 32-byte per-stripe BLAKE3 commitment (and full-file 32-byte hash on stripe 0)
    // concurrently with the writer finishing its last pwrite + subtree hash!
    let mut expected_stripe_commitment = [0u8; 32];
    let stripe_hash_read = recv.read_exact(&mut expected_stripe_commitment).await;
    let full_hash_read = if header.stripe_idx == 0 {
        let mut buf = [0u8; 32];
        let res = recv.read_exact(&mut buf).await;
        Some((buf, res))
    } else {
        None
    };

    let (cvs, actual_stripe_commitment) = writer_task
        .await
        .map_err(|e| TransportError::Handshake(format!("stripe writer join failed: {e}")))??;

    stripe_hash_read?;
    let expected_full_hash = match full_hash_read {
        Some((buf, res)) => {
            res?;
            Some(buf)
        }
        None => None,
    };

    if actual_stripe_commitment != expected_stripe_commitment {
        return Err(TransportError::Handshake(format!(
            "per-stripe BLAKE3 integrity check failed on stripe {}",
            header.stripe_idx
        )));
    }

    Ok(CompletedStripe {
        stripe_idx: header.stripe_idx,
        offset,
        stripe_len,
        cvs,
        expected_full_hash,
    })
}

// ---------------------------------------------------------------------------
// Single-stream file receive workers (supports raw 0x03 and framed V2 LZ4 0x05)
// ---------------------------------------------------------------------------

enum SingleFileWireChunk {
    Raw(Bytes),
    V2 {
        flags: u8,
        uncompressed_len: usize,
        payload: Vec<u8>,
    },
}

type WriterJoinHandle = tokio::task::JoinHandle<Result<Option<blake3::Hash>, TransportError>>;
type HasherJoinHandle = tokio::task::JoinHandle<blake3::Hash>;

struct RecvFileWorkers {
    write_tx: mpsc::Sender<SingleFileWireChunk>,
    hash_tx: Option<mpsc::Sender<Bytes>>,
    writer_task: WriterJoinHandle,
    hash_task: Option<HasherJoinHandle>,
}

fn spawn_recv_file_workers(
    tmp_path: PathBuf,
    total_bytes: u64,
    framed_v2: bool,
) -> RecvFileWorkers {
    let (write_tx, mut write_rx) = mpsc::channel::<SingleFileWireChunk>(FILE_RECV_CHANNEL_DEPTH);
    let use_parallel_hash = !framed_v2 && total_bytes > BULK_CHUNK_BYTES as u64;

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
        tokio::task::spawn_blocking(move || -> Result<Option<blake3::Hash>, TransportError> {
            let file = File::create(&tmp_path)?;
            let mut writer = std::io::BufWriter::with_capacity(BULK_CHUNK_BYTES, file);
            let mut inline_hasher = (!use_parallel_hash).then(blake3::Hasher::new);
            let mut decomp_buf = if framed_v2 {
                Vec::with_capacity(V2_CHUNK_BYTES)
            } else {
                Vec::new()
            };

            while let Some(chunk) = write_rx.blocking_recv() {
                match chunk {
                    SingleFileWireChunk::Raw(bytes) => {
                        if let Some(ref mut hasher) = inline_hasher {
                            hasher.update(&bytes);
                        }
                        writer.write_all(&bytes)?;
                    }
                    SingleFileWireChunk::V2 {
                        flags,
                        uncompressed_len,
                        payload,
                    } => {
                        let plain: &[u8] = if flags == V2_FLAG_RAW {
                            &payload
                        } else {
                            decomp_buf.clear();
                            let produced =
                                decompress_block_into(&payload, &mut decomp_buf, uncompressed_len)?;
                            if produced != uncompressed_len {
                                return Err(TransportError::Handshake(format!(
                                    "V2 LZ4 frame length mismatch: expected {uncompressed_len}, got {produced}"
                                )));
                            }
                            &decomp_buf
                        };
                        if let Some(ref mut hasher) = inline_hasher {
                            hasher.update(plain);
                        }
                        writer.write_all(plain)?;
                    }
                }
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

#[allow(clippy::too_many_lines)]
async fn stream_to_temp_file(
    recv: &mut RecvStream,
    tmp_path: &Path,
    total_bytes: u64,
    framed_v2: bool,
    received: Option<&AtomicU64>,
) -> Result<blake3::Hash, TransportError> {
    let RecvFileWorkers {
        write_tx,
        mut hash_tx,
        writer_task,
        hash_task,
    } = spawn_recv_file_workers(tmp_path.to_path_buf(), total_bytes, framed_v2);

    let mut remaining = total_bytes;
    let mut pipe_failed = false;

    if framed_v2 {
        while remaining > 0 {
            let (flags, uncompressed_len, wire_len) = match read_v2_frame_header(recv, remaining).await
            {
                Ok(h) => h,
                Err(e) => {
                    drop(write_tx);
                    drop(hash_tx);
                    drain_recv_workers(writer_task, hash_task).await;
                    return Err(e);
                }
            };
            let mut payload = vec![0u8; wire_len];
            if let Err(e) = recv.read_exact(&mut payload).await {
                drop(write_tx);
                drop(hash_tx);
                drain_recv_workers(writer_task, hash_task).await;
                return Err(TransportError::ReadExact(e));
            }
            remaining -= uncompressed_len as u64;
            if let Some(bytes) = received { bytes.fetch_add(uncompressed_len as u64, Ordering::Relaxed); }
            if write_tx
                .send(SingleFileWireChunk::V2 {
                    flags,
                    uncompressed_len,
                    payload,
                })
                .await
                .is_err()
            {
                pipe_failed = true;
                break;
            }
        }
    } else {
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
                    return Err(map_read_error(e));
                }
            };
            remaining -= chunk.bytes.len() as u64;
            if let Some(bytes) = received { bytes.fetch_add(chunk.bytes.len() as u64, Ordering::Relaxed); }
            if let Some(ref htx) = hash_tx
                && htx.send(chunk.bytes.clone()).await.is_err()
            {
                pipe_failed = true;
                break;
            }
            if write_tx
                .send(SingleFileWireChunk::Raw(chunk.bytes))
                .await
                .is_err()
            {
                pipe_failed = true;
                break;
            }
        }
    }

    drop(write_tx);
    drop(hash_tx.take());

    if pipe_failed {
        let writer_res = writer_task
            .await
            .map_err(|e| TransportError::Handshake(format!("bulk writer join failed: {e}")))?;
        if let Some(htask) = hash_task {
            let _ = htask.await;
        }
        writer_res?;
        return Err(TransportError::Handshake(
            "bulk writer exited before stream completed".to_owned(),
        ));
    }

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

// ---------------------------------------------------------------------------
// Wire framing helpers (V2 chunk frames, headers, trailers)
// ---------------------------------------------------------------------------

async fn write_typed_header_with_tag(
    send: &mut SendStream,
    tag: u8,
    header: &BulkPayloadHeader,
) -> Result<(), TransportError> {
    let encoded = encode_frame(header)?;
    let len = u32::try_from(encoded.len())
        .map_err(|_| TransportError::Handshake("bulk header too large".to_owned()))?;
    let mut buf = Vec::with_capacity(1 + 4 + encoded.len());
    buf.push(tag);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(&encoded);
    send.write_all(&buf).await?;
    Ok(())
}

async fn write_striped_header(
    send: &mut SendStream,
    header: &StripedBulkHeader,
) -> Result<(), TransportError> {
    let encoded = encode_frame(header)?;
    let len = u32::try_from(encoded.len())
        .map_err(|_| TransportError::Handshake("striped bulk header too large".to_owned()))?;
    let mut buf = Vec::with_capacity(1 + 4 + encoded.len());
    buf.push(STREAM_TAG_STRIPED_BULK);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(&encoded);
    send.write_all(&buf).await?;
    Ok(())
}

fn encode_v2_chunk_bytes(raw: &[u8]) -> Bytes {
    let budget = adaptive_budget_len(raw.len());
    let mut frame = Vec::with_capacity(9 + budget.min(raw.len()));
    frame.resize(9, 0);
    if let Some(comp_len) = compress_block_into(raw, &mut frame, budget) {
        frame[0] = V2_FLAG_LZ4;
        frame[1..5].copy_from_slice(&(raw.len() as u32).to_be_bytes());
        frame[5..9].copy_from_slice(&(comp_len as u32).to_be_bytes());
        Bytes::from(frame)
    } else {
        frame[0] = V2_FLAG_RAW;
        frame[1..5].copy_from_slice(&(raw.len() as u32).to_be_bytes());
        frame[5..9].copy_from_slice(&(raw.len() as u32).to_be_bytes());
        frame.extend_from_slice(raw);
        Bytes::from(frame)
    }
}

async fn write_v2_chunk(
    send: &mut SendStream,
    raw: &[u8],
    try_compress: bool,
) -> Result<(), TransportError> {
    if try_compress {
        let frame = encode_v2_chunk_bytes(raw);
        send.write_chunk(frame).await?;
    } else {
        let mut hdr = [0u8; 9];
        hdr[0] = V2_FLAG_RAW;
        hdr[1..5].copy_from_slice(&(raw.len() as u32).to_be_bytes());
        hdr[5..9].copy_from_slice(&(raw.len() as u32).to_be_bytes());
        send.write_all(&hdr).await?;
        send.write_all(raw).await?;
    }
    Ok(())
}

async fn read_v2_frame_header(
    recv: &mut RecvStream,
    remaining_total: u64,
) -> Result<(u8, usize, usize), TransportError> {
    let mut hdr = [0u8; 9];
    recv.read_exact(&mut hdr).await?;
    let flags = hdr[0];
    let uncompressed_len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let wire_len = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;

    if uncompressed_len == 0
        || uncompressed_len > MAX_V2_FRAME_UNCOMPRESSED
        || uncompressed_len as u64 > remaining_total
    {
        return Err(TransportError::Handshake(format!(
            "invalid V2 frame uncompressed_len {uncompressed_len} (remaining={remaining_total}, cap={MAX_V2_FRAME_UNCOMPRESSED})"
        )));
    }
    match flags {
        V2_FLAG_RAW => {
            if wire_len != uncompressed_len {
                return Err(TransportError::Handshake(format!(
                    "V2 raw frame length mismatch: wire={wire_len}, uncompressed={uncompressed_len}"
                )));
            }
        }
        V2_FLAG_LZ4 => {
            if wire_len == 0 || wire_len > uncompressed_len {
                return Err(TransportError::Handshake(format!(
                    "V2 LZ4 frame invalid wire_len {wire_len} for uncompressed_len {uncompressed_len}"
                )));
            }
        }
        other => {
            return Err(TransportError::Handshake(format!(
                "unknown V2 bulk chunk flag {other:#x}"
            )));
        }
    }
    Ok((flags, uncompressed_len, wire_len))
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

// ---------------------------------------------------------------------------
// Parallel BLAKE3 subtree helpers (`blake3::hazmat`)
// ---------------------------------------------------------------------------

struct SubtreeHasher {
    next_block_offset: u64,
    current_block_len: u64,
    hasher: blake3::Hasher,
    cvs: Vec<ChainingValue>,
}

impl SubtreeHasher {
    fn new(start_offset: u64) -> Self {
        debug_assert_eq!(start_offset % BLAKE3_SUBTREE_UNIT, 0);
        let mut hasher = blake3::Hasher::new();
        hasher.set_input_offset(start_offset);
        Self {
            next_block_offset: start_offset,
            current_block_len: 0,
            hasher,
            cvs: Vec::new(),
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let room = (BLAKE3_SUBTREE_UNIT - self.current_block_len) as usize;
            let take = data.len().min(room);
            self.hasher.update(&data[..take]);
            self.current_block_len += take as u64;
            data = &data[take..];

            if self.current_block_len == BLAKE3_SUBTREE_UNIT {
                self.cvs.push(self.hasher.finalize_non_root());
                self.next_block_offset += BLAKE3_SUBTREE_UNIT;
                self.current_block_len = 0;
                self.hasher = blake3::Hasher::new();
                self.hasher.set_input_offset(self.next_block_offset);
            }
        }
    }

    fn finish(mut self) -> (Vec<ChainingValue>, [u8; 32]) {
        if self.current_block_len > 0 {
            self.cvs.push(self.hasher.finalize_non_root());
        }
        let mut commitment = blake3::Hasher::new();
        for cv in &self.cvs {
            commitment.update(cv);
        }
        (self.cvs, *commitment.finalize().as_bytes())
    }
}

fn merge_cvs_non_root(cvs: &[ChainingValue]) -> ChainingValue {
    debug_assert!(!cvs.is_empty());
    if cvs.len() == 1 {
        return cvs[0];
    }
    let left_count = cvs.len().div_ceil(2).next_power_of_two();
    let left = merge_cvs_non_root(&cvs[..left_count]);
    let right = merge_cvs_non_root(&cvs[left_count..]);
    merge_subtrees_non_root(&left, &right, Mode::Hash)
}

fn merge_cvs_to_root(cvs: &[ChainingValue]) -> blake3::Hash {
    debug_assert!(cvs.len() >= 2);
    let left_count = cvs.len().div_ceil(2).next_power_of_two();
    let left = merge_cvs_non_root(&cvs[..left_count]);
    let right = merge_cvs_non_root(&cvs[left_count..]);
    merge_subtrees_root(&left, &right, Mode::Hash)
}

fn compute_stripe_ranges(total_bytes: u64, stripe_count: u16) -> Vec<(u64, u64)> {
    let n = u64::from(stripe_count.max(1));
    let base_blocks = (total_bytes / n) / BLAKE3_SUBTREE_UNIT;
    let stripe_base = base_blocks.max(1) * BLAKE3_SUBTREE_UNIT;
    let mut ranges = Vec::with_capacity(usize::from(stripe_count));
    let mut offset = 0u64;
    for idx in 0..stripe_count {
        let remaining = total_bytes.saturating_sub(offset);
        if remaining == 0 {
            break;
        }
        let len = if idx + 1 == stripe_count {
            remaining
        } else {
            stripe_base.min(remaining)
        };
        ranges.push((offset, len));
        offset += len;
    }
    ranges
}

fn next_transfer_id() -> u64 {
    let seq = STRIPED_TRANSFER_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    (nanos & 0xFFFF_FFFF_0000_0000) ^ seq
}

// ---------------------------------------------------------------------------
// Cross-platform safe positioned file I/O & path helpers
// ---------------------------------------------------------------------------

fn read_chunk_loop(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during positioned stripe read",
                ));
            }
            Ok(n) => {
                offset += n as u64;
                buf = &mut buf[n..];
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt as _;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during positioned stripe read",
                ));
            }
            Ok(n) => {
                offset += n as u64;
                buf = &mut buf[n..];
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    while !buf.is_empty() {
        match file.write_at(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "write_at returned 0 bytes",
                ));
            }
            Ok(n) => {
                offset += n as u64;
                buf = &buf[n..];
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt as _;
    while !buf.is_empty() {
        match file.seek_write(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "seek_write returned 0 bytes",
                ));
            }
            Ok(n) => {
                offset += n as u64;
                buf = &buf[n..];
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Create only normal directory components. Never follow an existing symlink
/// or junction underneath the user-selected inbox.
pub async fn create_shelf_directory(inbox: &Path, relative: &Path) -> Result<(), TransportError> {
    tokio::fs::create_dir_all(inbox).await?;
    let mut current = inbox.to_owned();
    for part in relative.components() {
        let std::path::Component::Normal(name) = part else {
            return Err(TransportError::Handshake("invalid folder component".into()));
        };
        current.push(name);
        if let Err(e) = tokio::fs::create_dir(&current).await {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e.into());
            }
            let meta = tokio::fs::symlink_metadata(&current).await?;
            #[cfg(windows)]
            let link = std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0;
            #[cfg(not(windows))]
            let link = meta.is_symlink();
            if link || !meta.is_dir() {
                return Err(TransportError::Handshake(
                    "unsafe inbox subdirectory".into(),
                ));
            }
        }
    }
    Ok(())
}

async fn prepare_shelf_paths(
    inbox_dir: &Path,
    payload_id: PayloadId,
    relative_path: &str,
) -> Result<(PathBuf, PathBuf), TransportError> {
    let safe_rel = sanitize_relative_path(relative_path)?;
    let final_path = inbox_dir.join(&safe_rel);
    create_shelf_directory(inbox_dir, safe_rel.parent().unwrap_or(Path::new(""))).await?;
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
    Ok((final_path, tmp_path))
}

async fn prepare_direct_staging_path(
    inbox_dir: &Path,
    request_id: u64,
) -> Result<PathBuf, TransportError> {
    let staging_dir = inbox_dir.join(".unbezel-staging");
    tokio::fs::create_dir_all(&staging_dir).await?;
    let seq = PART_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    Ok(staging_dir.join(format!(".direct-{request_id}-{nonce}-{seq}.part")))
}

fn map_read_error(err: quinn::ReadError) -> TransportError {
    match err {
        quinn::ReadError::ConnectionLost(ce) => TransportError::Connection(ce),
        other => TransportError::Handshake(format!("bulk stream read error: {other}")),
    }
}

/// Rejects path traversal, absolute roots, Windows drive/ADS colons, control characters, and
/// reserved DOS device names so landed files stay strictly confined to `inbox_dir` on all OSes.
pub fn sanitize_relative_path(raw: &str) -> Result<PathBuf, TransportError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(TransportError::Handshake(
            "invalid empty or NUL shelf path".to_owned(),
        ));
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(TransportError::Handshake(format!(
            "unsafe relative shelf path rejected: `{raw}`"
        )));
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(seg) => {
                let Some(seg_str) = seg.to_str() else {
                    return Err(TransportError::Handshake(format!(
                        "unsafe relative shelf path rejected: `{raw}`"
                    )));
                };
                if !is_safe_path_segment(seg_str) {
                    return Err(TransportError::Handshake(format!(
                        "unsafe relative shelf path rejected: `{raw}`"
                    )));
                }
                clean.push(seg_str);
            }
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
    if clean.is_absolute()
        || !clean
            .components()
            .all(|comp| matches!(comp, Component::Normal(_)))
    {
        return Err(TransportError::Handshake(format!(
            "unsafe relative shelf path rejected: `{raw}`"
        )));
    }
    Ok(clean)
}

fn is_safe_path_segment(seg: &str) -> bool {
    if seg.is_empty()
        || seg.contains([':', '/', '\\'])
        || seg.chars().any(char::is_control)
    {
        return false;
    }
    if seg.trim_matches([' ', '.']).is_empty() || matches!(seg.trim(), "." | "..") {
        return false;
    }
    let stem = seg
        .trim_end_matches([' ', '.'])
        .split('.')
        .next()
        .unwrap_or("");
    !is_windows_reserved_device_name(stem)
}

fn is_windows_reserved_device_name(stem: &str) -> bool {
    let bytes = stem.as_bytes();
    match bytes.len() {
        3 => {
            stem.eq_ignore_ascii_case("CON")
                || stem.eq_ignore_ascii_case("PRN")
                || stem.eq_ignore_ascii_case("AUX")
                || stem.eq_ignore_ascii_case("NUL")
        }
        4 => {
            // Four bytes need not be four characters. Compare the ASCII prefix as bytes.
            let prefix = &bytes[..3];
            let last = bytes[3];
            (prefix.eq_ignore_ascii_case(b"COM") || prefix.eq_ignore_ascii_case(b"LPT"))
                && (b'1'..=b'9').contains(&last)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn folder_transfer_rejects_links_below_inbox() {
        let inbox = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), inbox.path().join("alias")).unwrap();
        assert!(
            create_shelf_directory(inbox.path(), Path::new("alias/escaped"))
                .await
                .is_err()
        );
        assert!(!outside.path().join("escaped").exists());
    }

    #[test]
    fn sanitize_relative_path_rejects_colon_ads_reserved_and_accepts_valid_paths() {
        for bad in [
            "sub中文/C:",
            "sub中文/C:evil.txt",
            "C:/foo",
            "C:\\foo",
            "c:relative.txt",
            "foo:bar",
            "file.txt:zone.identifier",
            "dir/file.txt:$DATA",
            ":stream",
            "\\\\?\\C:\\Users\\admin",
            "\\\\.\\COM1",
            "CON",
            "sub/con.txt",
            "sub/NUL",
            "sub/COM1.log",
            "sub/lpt9",
            "...",
            "sub/.. ",
            "   ",
            "foo\0bar.txt",
            "foo\nbar.txt",
        ] {
            assert!(
                sanitize_relative_path(bad).is_err(),
                "expected `{bad:?}` to be rejected"
            );
        }

        assert_eq!(
            sanitize_relative_path("clips/demo.mp4").unwrap(),
            PathBuf::from("clips").join("demo.mp4")
        );
        assert_eq!(
            sanitize_relative_path("相册/周末/02.jpg").unwrap(),
            PathBuf::from("相册").join("周末").join("02.jpg")
        );
        assert_eq!(
            sanitize_relative_path("./docs/report (2).bin").unwrap(),
            PathBuf::from("docs").join("report (2).bin")
        );
        assert_eq!(
            sanitize_relative_path(".gitignore").unwrap(),
            PathBuf::from(".gitignore")
        );
        assert_eq!(
            sanitize_relative_path("sub/console.txt").unwrap(),
            PathBuf::from("sub").join("console.txt")
        );
        assert_eq!(
            sanitize_relative_path("sub/com10.txt").unwrap(),
            PathBuf::from("sub").join("com10.txt")
        );
    }

    #[test]
    fn parallel_blake3_subtree_merge_matches_standard_hash_across_sizes() {
        let sizes: [usize; 8] = [
            2 * 1024 * 1024,
            3 * 1024 * 1024,
            3 * 1024 * 1024 + 137,
            5 * 1024 * 1024 + 1,
            16 * 1024 * 1024,
            17 * 1024 * 1024 + 999,
            19 * 1024 * 1024 + 1024,
            20 * 1024 * 1024 - 1,
        ];

        for size in sizes {
            let data: Vec<u8> = (0..size).map(|i| (i.wrapping_mul(31) ^ (i >> 8)) as u8).collect();
            let expected = blake3::hash(&data);

            let ranges = compute_stripe_ranges(size as u64, STRIPE_COUNT);
            let mut all_cvs = Vec::new();
            for (offset, len) in ranges {
                let mut h = SubtreeHasher::new(offset);
                let slice = &data[offset as usize..(offset + len) as usize];
                // Feed irregular chunk sizes to verify boundary splitting.
                for chunk in slice.chunks(196_613) {
                    h.update(chunk);
                }
                let (cvs, _) = h.finish();
                all_cvs.extend(cvs);
            }
            let merged = merge_cvs_to_root(&all_cvs);
            assert_eq!(merged, expected, "mismatch for size={size}");
        }
    }
}
