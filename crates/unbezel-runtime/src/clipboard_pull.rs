//! Backward-compatible on-demand desktop clipboard snapshot pull protocol.
//!
//! Uses existing `ControlMessage::TableSyncRequest` namespaces and Lane-3 `Clipboard` bulk
//! streams (`PayloadId` prefix `0xc1f2`) so v0.3.0 wire compatibility is strictly preserved.
//! Designed for iOS `AppIntent` / Shortcuts incremental background pulls (images & text).

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use unbezel_platform::ClipboardBackend;
use unbezel_proto::PayloadId;

static NEXT_CLIP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Atomically writes a pulled image payload into `output_dir` and returns the written file path.
pub fn write_pulled_clipboard_image(
    output_dir: &Path,
    mime_type: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(output_dir).map_err(|e| format!("无法创建剪贴板缓存目录: {e}"))?;
    let ext = file_extension_for_mime(mime_type);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let seq = NEXT_CLIP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = output_dir.join(format!("clipboard-{ts}-{seq}.{ext}"));
    unbezel_transport::storage::write_atomic(&path, bytes)
        .map_err(|e| format!("写入剪贴板图片缓存失败: {e}"))?;
    Ok(path)
}

/// Hard upper bound for a single on-demand mobile clipboard pull (16 MiB).
pub const MAX_CLIPBOARD_PULL_BYTES: u64 = 16 * 1024 * 1024;
/// Default ceiling for mobile clipboard pulls over LAN.
pub const DEFAULT_CLIPBOARD_PULL_BYTES: u64 = MAX_CLIPBOARD_PULL_BYTES;
/// Wire prefix for an on-demand clipboard snapshot pull request (`TableSyncRequest::circle_id`).
pub const CLIPBOARD_PULL_REQ_PREFIX: &str = "__unbezel_clip_pull_v1__:";
/// Wire prefix for an on-demand clipboard snapshot pull response (`TableSyncRequest::circle_id`).
pub const CLIPBOARD_PULL_RESP_PREFIX: &str = "__unbezel_clip_pull_resp_v1__:";

/// Reserved `PayloadId` namespace (`0xc1f2`) isolating on-demand clipboard pulls from ordinary
/// offers (`1..`), file-clipboard (`0xc1f1`), file-drag (`0xd1f1`), and shelf items (`1_000_000..`).
#[must_use]
pub const fn pull_payload_id(nonce: u64) -> PayloadId {
    PayloadId(0xc1f2_0000_0000_0000 | (nonce & 0x0000_ffff_ffff_ffff))
}

/// Returns `true` when `id` belongs to the on-demand clipboard pull bulk namespace.
#[must_use]
pub const fn is_clipboard_pull_payload(id: PayloadId) -> bool {
    id.0 >> 48 == 0xc1f2
}

/// Content preference requested by the pulling mobile client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClipboardPullPreference {
    /// Prefer raster image (`image/*`) when present; fall back to `text/plain`.
    #[default]
    Auto,
    /// Only return raster images (`image/*`).
    Image,
    /// Only return plain text (`text/plain`).
    Text,
}

impl ClipboardPullPreference {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Image => "image",
            Self::Text => "text",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "image" | "img" | "png" | "screenshot" => Self::Image,
            "text" | "plain" | "text/plain" => Self::Text,
            _ => Self::Auto,
        }
    }
}

/// Wire-encoded request carried inside `ControlMessage::TableSyncRequest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardPullRequest {
    pub nonce: u64,
    pub prefer: ClipboardPullPreference,
    pub known_digest: Option<String>,
    pub max_bytes: u64,
}

impl ClipboardPullRequest {
    #[must_use]
    pub fn encode(&self) -> String {
        let digest = self
            .known_digest
            .as_deref()
            .filter(|d| is_valid_hex_digest(d))
            .unwrap_or("-");
        let cap = self.max_bytes.clamp(1, MAX_CLIPBOARD_PULL_BYTES);
        format!(
            "{CLIPBOARD_PULL_REQ_PREFIX}{}:{}:{digest}:{cap}",
            self.nonce & 0x0000_ffff_ffff_ffff,
            self.prefer.as_str(),
        )
    }

    #[must_use]
    pub fn parse(circle_id: &str) -> Option<Self> {
        let rest = circle_id.strip_prefix(CLIPBOARD_PULL_REQ_PREFIX)?;
        let mut parts = rest.split(':');
        let nonce = parts.next()?.parse::<u64>().ok()?;
        let prefer = ClipboardPullPreference::parse(parts.next()?);
        let digest_raw = parts.next()?;
        let max_bytes = parts.next()?.parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let known_digest = if digest_raw == "-" || digest_raw.is_empty() {
            None
        } else if is_valid_hex_digest(digest_raw) {
            Some(digest_raw.to_ascii_lowercase())
        } else {
            return None;
        };
        Some(Self {
            nonce: nonce & 0x0000_ffff_ffff_ffff,
            prefer,
            known_digest,
            max_bytes: max_bytes.clamp(1, MAX_CLIPBOARD_PULL_BYTES),
        })
    }
}

/// Wire-encoded response header carried inside `ControlMessage::TableSyncRequest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPullHeader {
    Ok {
        nonce: u64,
        digest: String,
        mime_type: String,
        byte_len: u64,
        age_ms: Option<u64>,
    },
    Unchanged {
        nonce: u64,
        digest: String,
        mime_type: String,
        byte_len: u64,
        age_ms: Option<u64>,
    },
    Empty {
        nonce: u64,
    },
    TooLarge {
        nonce: u64,
        byte_len: u64,
    },
    Denied {
        nonce: u64,
    },
}

impl ClipboardPullHeader {
    #[must_use]
    pub const fn nonce(&self) -> u64 {
        match self {
            Self::Ok { nonce, .. }
            | Self::Unchanged { nonce, .. }
            | Self::Empty { nonce }
            | Self::TooLarge { nonce, .. }
            | Self::Denied { nonce } => *nonce,
        }
    }

    #[must_use]
    pub fn encode(&self) -> String {
        match self {
            Self::Ok {
                nonce,
                digest,
                mime_type,
                byte_len,
                age_ms,
            } => {
                let age = age_ms.map_or_else(|| "-".to_owned(), |v| v.to_string());
                format!(
                    "{CLIPBOARD_PULL_RESP_PREFIX}{nonce}:ok:{digest}:{mime_type}:{byte_len}:{age}"
                )
            }
            Self::Unchanged {
                nonce,
                digest,
                mime_type,
                byte_len,
                age_ms,
            } => {
                let age = age_ms.map_or_else(|| "-".to_owned(), |v| v.to_string());
                format!(
                    "{CLIPBOARD_PULL_RESP_PREFIX}{nonce}:unchanged:{digest}:{mime_type}:{byte_len}:{age}"
                )
            }
            Self::Empty { nonce } => format!("{CLIPBOARD_PULL_RESP_PREFIX}{nonce}:empty"),
            Self::TooLarge { nonce, byte_len } => {
                format!("{CLIPBOARD_PULL_RESP_PREFIX}{nonce}:too_large:{byte_len}")
            }
            Self::Denied { nonce } => format!("{CLIPBOARD_PULL_RESP_PREFIX}{nonce}:denied"),
        }
    }

    #[must_use]
    pub fn parse(circle_id: &str) -> Option<Self> {
        let rest = circle_id.strip_prefix(CLIPBOARD_PULL_RESP_PREFIX)?;
        let mut parts = rest.split(':');
        let nonce = parts.next()?.parse::<u64>().ok()? & 0x0000_ffff_ffff_ffff;
        let status = parts.next()?;
        match status {
            "ok" | "unchanged" => {
                let digest = parts.next()?.to_ascii_lowercase();
                let mime_type = parts.next()?.to_owned();
                let byte_len = parts.next()?.parse::<u64>().ok()?;
                let age_raw = parts.next()?;
                if parts.next().is_some()
                    || !is_valid_hex_digest(&digest)
                    || !is_allowed_pull_mime(&mime_type)
                {
                    return None;
                }
                let age_ms = if age_raw == "-" {
                    None
                } else {
                    Some(age_raw.parse::<u64>().ok()?)
                };
                if status == "ok" {
                    Some(Self::Ok {
                        nonce,
                        digest,
                        mime_type,
                        byte_len,
                        age_ms,
                    })
                } else {
                    Some(Self::Unchanged {
                        nonce,
                        digest,
                        mime_type,
                        byte_len,
                        age_ms,
                    })
                }
            }
            "empty" => parts.next().is_none().then_some(Self::Empty { nonce }),
            "too_large" => {
                let byte_len = parts.next()?.parse::<u64>().ok()?;
                parts
                    .next()
                    .is_none()
                    .then_some(Self::TooLarge { nonce, byte_len })
            }
            "denied" => parts.next().is_none().then_some(Self::Denied { nonce }),
            _ => None,
        }
    }
}

/// Resolved result of a single desktop clipboard pull RPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPullResult {
    Fetched {
        mime_type: String,
        bytes: Vec<u8>,
        digest: String,
        age_ms: Option<u64>,
    },
    Unchanged {
        mime_type: String,
        digest: String,
        byte_len: u64,
        age_ms: Option<u64>,
    },
    Empty,
    TooLarge {
        byte_len: u64,
    },
    Denied,
}

/// Result of reading the desktop host's current local clipboard for a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalClipboardSnapshot {
    Ready {
        mime_type: String,
        bytes: Vec<u8>,
        digest: String,
        meta_seq: Option<u64>,
        os_seq: Option<u64>,
        file_seq: Option<u64>,
        from_file: bool,
    },
    TooLarge {
        byte_len: u64,
        from_file: bool,
    },
    Empty,
}

/// Computes the canonical 128-bit (32 hex chars) BLAKE3 content digest over `(mime_type, bytes)`.
#[must_use]
pub fn compute_clipboard_digest(mime_type: &str, bytes: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(mime_type.as_bytes());
    hasher.update(b":");
    hasher.update(bytes);
    let hex = hasher.finalize().to_hex();
    hex.as_str()[..32].to_owned()
}

/// Validates that `mime` is an expected, safe clipboard pull MIME type.
#[must_use]
pub fn is_allowed_pull_mime(mime: &str) -> bool {
    matches!(
        mime,
        "text/plain" | "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    )
}

/// Returns `true` when `mime` represents an image payload.
#[must_use]
pub fn is_image_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    )
}

/// Returns a safe file extension for an image clipboard MIME type.
#[must_use]
pub fn file_extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "txt",
    }
}

fn is_valid_hex_digest(s: &str) -> bool {
    (16..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Captures the desktop's current user-originated clipboard (PNG/TIFF/DIB images, text, or a
/// single copied image file fallback for screenshot tools that place a temp file URL on disk).
///
/// Re-verifies both the OS clipboard sequence and metadata sequence after reading payload bytes so
/// a concurrent local or remote clipboard write (such as an incoming OTP) can never leak bytes
/// under an earlier generation token.
pub fn read_local_clipboard_snapshot(
    clipboard: &dyn ClipboardBackend,
    prefer: ClipboardPullPreference,
    max_bytes: u64,
    allow_file_fallback: bool,
) -> LocalClipboardSnapshot {
    let cap = max_bytes.clamp(1, MAX_CLIPBOARD_PULL_BYTES);

    for _attempt in 0..2 {
        let mut generation_changed = false;

        let os_seq_before = clipboard.local_clipboard_sequence();
        if let Ok(Some(meta)) = clipboard.read_current_local_meta() {
            let chosen = match prefer {
                ClipboardPullPreference::Image => meta
                    .mime_types
                    .iter()
                    .find(|m| m.as_str() == "image/png")
                    .cloned(),
                ClipboardPullPreference::Text => meta
                    .mime_types
                    .iter()
                    .find(|m| m.as_str() == "text/plain")
                    .cloned(),
                ClipboardPullPreference::Auto => meta
                    .mime_types
                    .iter()
                    .find(|m| m.as_str() == "image/png")
                    .or_else(|| meta.mime_types.iter().find(|m| m.as_str() == "text/plain"))
                    .cloned(),
            };
            if let Some(mime) = chosen {
                if mime == "image/png" && meta.total_bytes > cap {
                    let os_seq_after = clipboard.local_clipboard_sequence();
                    let meta_after = clipboard.read_current_local_meta().ok().flatten();
                    if os_seq_after == os_seq_before
                        && meta_after.is_some_and(|m| m.sequence == meta.sequence)
                    {
                        return LocalClipboardSnapshot::TooLarge {
                            byte_len: meta.total_bytes,
                            from_file: false,
                        };
                    }
                    generation_changed = true;
                } else if let Ok(bytes) = clipboard.read_local_bytes(&mime) {
                    let os_seq_after = clipboard.local_clipboard_sequence();
                    let meta_after = clipboard.read_current_local_meta().ok().flatten();
                    let stable = os_seq_after == os_seq_before
                        && meta_after.is_some_and(|m| m.sequence == meta.sequence);
                    if !stable {
                        generation_changed = true;
                    } else if !bytes.is_empty() {
                        if (bytes.len() as u64) > cap {
                            return LocalClipboardSnapshot::TooLarge {
                                byte_len: bytes.len() as u64,
                                from_file: false,
                            };
                        }
                        let digest = compute_clipboard_digest(&mime, &bytes);
                        return LocalClipboardSnapshot::Ready {
                            mime_type: mime,
                            bytes,
                            digest,
                            meta_seq: Some(meta.sequence),
                            os_seq: os_seq_after,
                            file_seq: None,
                            from_file: false,
                        };
                    }
                }
            }
        }

        if generation_changed {
            continue;
        }

        // Fallback for screenshot apps or single copied image files where the OS pasteboard
        // carries only a single local image file path without inline PNG bytes.
        if allow_file_fallback && prefer != ClipboardPullPreference::Text {
            let file_seq_before = clipboard.file_clipboard_sequence();
            let file_os_seq_before = clipboard.local_clipboard_sequence();
            if let Ok(paths) = clipboard.read_local_files()
                && paths.len() == 1
            {
                let snap =
                    read_single_image_file(&paths[0], cap, file_seq_before, file_os_seq_before);
                let file_seq_after = clipboard.file_clipboard_sequence();
                let file_os_seq_after = clipboard.local_clipboard_sequence();
                if file_seq_after == file_seq_before && file_os_seq_after == file_os_seq_before {
                    return snap;
                }
                continue;
            }
        }

        break;
    }

    LocalClipboardSnapshot::Empty
}

fn read_single_image_file(
    path: &Path,
    cap: u64,
    file_seq: Option<u64>,
    os_seq: Option<u64>,
) -> LocalClipboardSnapshot {
    let Some(_ext_mime) = image_mime_from_extension(path) else {
        return LocalClipboardSnapshot::Empty;
    };
    let Ok(meta) = std::fs::metadata(path) else {
        return LocalClipboardSnapshot::Empty;
    };
    if !meta.is_file() || meta.len() == 0 {
        return LocalClipboardSnapshot::Empty;
    }
    if meta.len() > cap {
        return LocalClipboardSnapshot::TooLarge {
            byte_len: meta.len(),
            from_file: true,
        };
    }
    let Ok(bytes) = std::fs::read(path) else {
        return LocalClipboardSnapshot::Empty;
    };
    if bytes.is_empty() {
        return LocalClipboardSnapshot::Empty;
    }
    if (bytes.len() as u64) > cap {
        return LocalClipboardSnapshot::TooLarge {
            byte_len: bytes.len() as u64,
            from_file: true,
        };
    }
    let Some(mime) = detect_image_mime_from_magic(&bytes) else {
        return LocalClipboardSnapshot::Empty;
    };
    let digest = compute_clipboard_digest(mime, &bytes);
    LocalClipboardSnapshot::Ready {
        mime_type: mime.to_owned(),
        bytes,
        digest,
        meta_seq: None,
        os_seq,
        file_seq,
        from_file: true,
    }
}

fn image_mime_from_extension(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

fn detect_image_mime_from_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_header_roundtrip_and_reject_malformed_inputs() {
        let req = ClipboardPullRequest {
            nonce: 42,
            prefer: ClipboardPullPreference::Auto,
            known_digest: Some("0123456789abcdef0123456789abcdef".to_owned()),
            max_bytes: 8 * 1024 * 1024,
        };
        let encoded = req.encode();
        assert_eq!(ClipboardPullRequest::parse(&encoded), Some(req));

        let req_force = ClipboardPullRequest {
            nonce: 7,
            prefer: ClipboardPullPreference::Image,
            known_digest: None,
            max_bytes: MAX_CLIPBOARD_PULL_BYTES,
        };
        assert_eq!(
            ClipboardPullRequest::parse(&req_force.encode()),
            Some(req_force)
        );
        assert!(
            ClipboardPullRequest::parse("__unbezel_clip_pull_v1__:7:auto:not-hex!:100").is_none()
        );

        let ok = ClipboardPullHeader::Ok {
            nonce: 42,
            digest: "abcdef0123456789abcdef0123456789".to_owned(),
            mime_type: "image/png".to_owned(),
            byte_len: 12345,
            age_ms: Some(900),
        };
        assert_eq!(ClipboardPullHeader::parse(&ok.encode()), Some(ok));

        let unchanged = ClipboardPullHeader::Unchanged {
            nonce: 42,
            digest: "abcdef0123456789abcdef0123456789".to_owned(),
            mime_type: "text/plain".to_owned(),
            byte_len: 55,
            age_ms: None,
        };
        assert_eq!(
            ClipboardPullHeader::parse(&unchanged.encode()),
            Some(unchanged)
        );

        assert_eq!(
            ClipboardPullHeader::parse(&ClipboardPullHeader::Empty { nonce: 9 }.encode()),
            Some(ClipboardPullHeader::Empty { nonce: 9 })
        );
        assert_eq!(
            ClipboardPullHeader::parse(
                &ClipboardPullHeader::TooLarge {
                    nonce: 9,
                    byte_len: 999
                }
                .encode()
            ),
            Some(ClipboardPullHeader::TooLarge {
                nonce: 9,
                byte_len: 999
            })
        );
        assert_eq!(
            ClipboardPullHeader::parse(&ClipboardPullHeader::Denied { nonce: 9 }.encode()),
            Some(ClipboardPullHeader::Denied { nonce: 9 })
        );
        // Reject disallowed MIME types
        assert!(
            ClipboardPullHeader::parse(
                "__unbezel_clip_pull_resp_v1__:1:ok:0123456789abcdef0123456789abcdef:application/octet-stream:10:0"
            )
            .is_none()
        );
    }

    #[test]
    fn payload_id_namespace_is_disjoint() {
        let id = pull_payload_id(12345);
        assert!(is_clipboard_pull_payload(id));
        assert!(!id.is_clipboard_files());
        assert!(!id.is_drag_files());
        assert!(!is_clipboard_pull_payload(PayloadId::clipboard_files(
            12345
        )));
        assert!(!is_clipboard_pull_payload(PayloadId::drag_files(12345)));
        assert!(!is_clipboard_pull_payload(PayloadId(12345)));
    }

    #[test]
    fn single_image_file_fallback_reads_valid_png_and_skips_non_images() {
        let dir =
            std::env::temp_dir().join(format!("unbezel-clip-pull-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let png_path = dir.join("shot.png");
        let fake_png = b"\x89PNG\r\n\x1a\nfake-payload";
        std::fs::write(&png_path, fake_png).expect("write fake png");

        let snap = read_single_image_file(&png_path, 1024, Some(9), Some(9));
        match snap {
            LocalClipboardSnapshot::Ready {
                mime_type,
                bytes,
                file_seq,
                from_file,
                ..
            } => {
                assert_eq!(mime_type, "image/png");
                assert_eq!(bytes, fake_png);
                assert_eq!(file_seq, Some(9));
                assert!(from_file);
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        let pdf_path = dir.join("doc.pdf");
        std::fs::write(&pdf_path, b"%PDF-1.7").expect("write pdf");
        assert_eq!(
            read_single_image_file(&pdf_path, 1024, Some(10), Some(10)),
            LocalClipboardSnapshot::Empty
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_discards_bytes_when_clipboard_generation_changes_mid_read() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use unbezel_platform::{LocalClipboardMeta, PlatformError};
        use unbezel_proto::PayloadOffer;

        #[derive(Debug)]
        struct RacyClipboard {
            os_seq: AtomicU64,
            remote_overwrote: std::sync::atomic::AtomicBool,
        }

        impl ClipboardBackend for RacyClipboard {
            fn local_clipboard_sequence(&self) -> Option<u64> {
                if self.remote_overwrote.load(Ordering::Acquire) {
                    None
                } else {
                    Some(self.os_seq.load(Ordering::Acquire))
                }
            }

            fn read_local_meta(&self) -> Result<Option<LocalClipboardMeta>, PlatformError> {
                if self.remote_overwrote.load(Ordering::Acquire) {
                    return Ok(None);
                }
                Ok(Some(LocalClipboardMeta {
                    sequence: self.os_seq.load(Ordering::Acquire),
                    mime_types: vec!["text/plain".to_owned()],
                    total_bytes: 5,
                }))
            }

            fn read_local_bytes(&self, _mime: &str) -> Result<Vec<u8>, PlatformError> {
                // Simulate a remote OTP write landing right as we read clipboard bytes.
                self.os_seq.fetch_add(1, Ordering::AcqRel);
                self.remote_overwrote.store(true, Ordering::Release);
                Ok(b"SECRET-OTP-123456".to_vec())
            }

            fn advertise_remote_lazy(&self, _offer: &PayloadOffer) -> Result<(), PlatformError> {
                Ok(())
            }

            fn write_local_bytes(&self, _mime: &str, _bytes: &[u8]) -> Result<(), PlatformError> {
                Ok(())
            }
        }

        let racy = RacyClipboard {
            os_seq: AtomicU64::new(1),
            remote_overwrote: std::sync::atomic::AtomicBool::new(false),
        };
        let snap = read_local_clipboard_snapshot(&racy, ClipboardPullPreference::Auto, 4096, false);
        assert_eq!(
            snap,
            LocalClipboardSnapshot::Empty,
            "generation change mid-read must discard sensitive remote-written bytes"
        );
    }
}
