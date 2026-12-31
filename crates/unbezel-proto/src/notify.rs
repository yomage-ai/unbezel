//! Privacy-first, metadata-only cross-device notification payloads ("不用抓全文").
//!
//! These frames are strictly append-only in [`crate::ControlMessage`], gated behind
//! [`DEVICE_NOTIFY_CAP_PROBE`] so older peers never receive unknown discriminants, and
//! strictly scoped to `PeerRelation::Personal` links in `unbezel-runtime`.
//!
//! Privacy invariants:
//! - Never carry full message bodies or chat window titles; every string field is strictly
//!   bounded in UTF-8 bytes and rejects control / bidi-override characters.
//! - Payloads are ephemeral and memory-only — never persisted to disk or written verbatim to logs.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum UTF-8 byte length of [`DeviceNotification::notification_id`] and
/// [`DeviceNotificationDismiss::notification_id`].
pub const MAX_NOTIFICATION_ID_BYTES: usize = 128;
/// Maximum UTF-8 byte length of [`DeviceNotification::app_id`] and
/// [`DeviceNotificationDismiss::app_id`].
pub const MAX_NOTIFICATION_APP_ID_BYTES: usize = 128;
/// Maximum UTF-8 byte length of [`DeviceNotification::app_name`].
pub const MAX_NOTIFICATION_APP_NAME_BYTES: usize = 64;
/// Maximum UTF-8 byte length of [`DeviceNotification::summary`].
pub const MAX_NOTIFICATION_SUMMARY_BYTES: usize = 128;

/// Backward-compatible v3 capability probe sent via `ControlMessage::TableSyncRequest`
/// indicating support for `ControlMessage::DeviceNotification` and
/// `ControlMessage::DeviceNotificationDismiss`.
///
/// Legacy v3 peers ignore unknown `TableSyncRequest` circle IDs and therefore never receive
/// the append-only notification variants.
pub const DEVICE_NOTIFY_CAP_PROBE: &str = "__unbezel_cap_device_notify_v1__";

/// Category of a lightweight privacy-first cross-device notification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    /// Real-time application alert (e.g. Android notification posted or Windows taskbar flash).
    #[default]
    AppAlert,
    /// Unread badge transition (e.g. macOS Dock `AXStatusLabel`).
    AppBadge,
    /// Script, CLI, or background task event (e.g. `unbezel-cli ctl notify`).
    TaskEvent,
}

impl NotificationKind {
    /// Canonical lowercase `snake_case` representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AppAlert => "app_alert",
            Self::AppBadge => "app_badge",
            Self::TaskEvent => "task_event",
        }
    }

    /// Parses a `snake_case` or kebab-case notification kind string.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "app_alert" | "app-alert" | "alert" => Some(Self::AppAlert),
            "app_badge" | "app-badge" | "badge" => Some(Self::AppBadge),
            "task_event" | "task-event" | "task" => Some(Self::TaskEvent),
            _ => None,
        }
    }
}

/// Validation failure returned by [`DeviceNotification::validate`],
/// [`DeviceNotification::sanitized`], [`DeviceNotificationDismiss::validate`], and
/// [`DeviceNotificationDismiss::sanitized`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NotificationValidationError {
    #[error("notification field `{field}` must not be empty")]
    EmptyField { field: &'static str },
    #[error(
        "notification field `{field}` exceeds maximum length ({actual_bytes} > {max_bytes} bytes)"
    )]
    FieldTooLong {
        field: &'static str,
        max_bytes: usize,
        actual_bytes: usize,
    },
    #[error("notification field `{field}` contains forbidden control or formatting characters")]
    ForbiddenControlChar { field: &'static str },
    #[error("notification dismiss must specify at least one of `notification_id` or `app_id`")]
    MissingDismissTarget,
}

/// Lightweight, metadata-only cross-device notification payload ("不用抓全文").
///
/// Every field carries `#[serde(default)]` for forward/backward compatibility in JSON
/// interfaces while wire encoding via `postcard` remains strictly positional.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceNotification {
    /// Stable identifier for updates and targeted dismissals (max 128 UTF-8 bytes).
    pub notification_id: String,
    /// Stable application identifier (bundle ID / package name / exe name, max 128 UTF-8 bytes).
    pub app_id: String,
    /// Human-friendly application display name (max 64 UTF-8 bytes).
    pub app_name: String,
    /// Optional unread count reported by badge/notification metadata.
    pub unread_count: Option<u32>,
    /// Optional short privacy-safe label (max 128 UTF-8 bytes, e.g. `"3 条新消息"` or CLI title;
    /// never message bodies).
    pub summary: Option<String>,
    /// Notification category.
    pub kind: NotificationKind,
    /// Sender wall-clock timestamp in Unix epoch milliseconds.
    pub timestamp_ms: u64,
}

impl DeviceNotification {
    /// Strictly validates every field against byte caps and control-character rules.
    ///
    /// Intended for receive-side wire validation and strict API boundaries where malformed
    /// or oversized payloads must be rejected rather than silently mutated.
    pub fn validate(&self) -> Result<(), NotificationValidationError> {
        validate_required_field(
            "notification_id",
            &self.notification_id,
            MAX_NOTIFICATION_ID_BYTES,
        )?;
        validate_required_field("app_id", &self.app_id, MAX_NOTIFICATION_APP_ID_BYTES)?;
        validate_required_field("app_name", &self.app_name, MAX_NOTIFICATION_APP_NAME_BYTES)?;
        if let Some(ref summary) = self.summary {
            validate_optional_field("summary", summary, MAX_NOTIFICATION_SUMMARY_BYTES)?;
        }
        Ok(())
    }

    /// Returns `true` when [`Self::validate`] succeeds.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.validate().is_ok()
    }

    /// Sanitizes sender-provided fields by stripping control/bidi characters, collapsing
    /// whitespace, and truncating on valid UTF-8 codepoint boundaries to protocol byte caps.
    ///
    /// Returns an error if any required field (`notification_id`, `app_id`, `app_name`) is
    /// empty after sanitization. Any sanitized result is guaranteed to pass [`Self::validate`].
    pub fn sanitized(mut self) -> Result<Self, NotificationValidationError> {
        self.notification_id =
            sanitize_notify_identifier(&self.notification_id, MAX_NOTIFICATION_ID_BYTES);
        self.app_id = sanitize_notify_identifier(&self.app_id, MAX_NOTIFICATION_APP_ID_BYTES);
        self.app_name = sanitize_notify_label(&self.app_name, MAX_NOTIFICATION_APP_NAME_BYTES);
        self.summary = self
            .summary
            .as_deref()
            .map(|s| sanitize_notify_label(s, MAX_NOTIFICATION_SUMMARY_BYTES))
            .filter(|s| !s.is_empty());
        self.validate()?;
        Ok(self)
    }
}

/// Lightweight dismissal notice clearing a prior [`DeviceNotification`] by ID and/or app.
///
/// At least one of `notification_id` or `app_id` must be populated:
/// - `notification_id: Some(...)` dismisses a specific notification (optionally scoped to `app_id`).
/// - `notification_id: None, app_id: Some(...)` dismisses active alerts for that application
///   (e.g. macOS Dock badge cleared or Windows app focused).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceNotificationDismiss {
    /// Specific notification ID to dismiss (max 128 UTF-8 bytes), if known.
    pub notification_id: Option<String>,
    /// Application identifier whose active notifications were cleared (max 128 UTF-8 bytes).
    pub app_id: Option<String>,
    /// Sender wall-clock timestamp in Unix epoch milliseconds.
    pub timestamp_ms: u64,
}

impl DeviceNotificationDismiss {
    /// Creates a dismissal targeting a single notification ID (with optional `app_id`).
    #[must_use]
    pub fn by_id(
        notification_id: impl Into<String>,
        app_id: Option<String>,
        timestamp_ms: u64,
    ) -> Self {
        Self {
            notification_id: Some(notification_id.into()),
            app_id,
            timestamp_ms,
        }
    }

    /// Creates a dismissal clearing all active notifications for `app_id`.
    #[must_use]
    pub fn by_app(app_id: impl Into<String>, timestamp_ms: u64) -> Self {
        Self {
            notification_id: None,
            app_id: Some(app_id.into()),
            timestamp_ms,
        }
    }

    /// Strictly validates target presence, byte caps, and control-character rules.
    pub fn validate(&self) -> Result<(), NotificationValidationError> {
        let mut has_target = false;
        if let Some(ref id) = self.notification_id {
            validate_required_field("notification_id", id, MAX_NOTIFICATION_ID_BYTES)?;
            has_target = true;
        }
        if let Some(ref app_id) = self.app_id {
            validate_required_field("app_id", app_id, MAX_NOTIFICATION_APP_ID_BYTES)?;
            has_target = true;
        }
        if !has_target {
            return Err(NotificationValidationError::MissingDismissTarget);
        }
        Ok(())
    }

    /// Returns `true` when [`Self::validate`] succeeds.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.validate().is_ok()
    }

    /// Sanitizes identifier fields to protocol byte caps and drops empty optional targets.
    ///
    /// Returns [`NotificationValidationError::MissingDismissTarget`] if neither target remains
    /// non-empty after sanitization.
    pub fn sanitized(mut self) -> Result<Self, NotificationValidationError> {
        self.notification_id = self
            .notification_id
            .as_deref()
            .map(|s| sanitize_notify_identifier(s, MAX_NOTIFICATION_ID_BYTES))
            .filter(|s| !s.is_empty());
        self.app_id = self
            .app_id
            .as_deref()
            .map(|s| sanitize_notify_identifier(s, MAX_NOTIFICATION_APP_ID_BYTES))
            .filter(|s| !s.is_empty());
        self.validate()?;
        Ok(self)
    }
}

/// Returns `true` for ASCII/Unicode control chars, line/paragraph separators, and Unicode
/// bidirectional override controls that must never appear in single-line notification metadata.
#[must_use]
pub const fn is_forbidden_notify_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{2028}'
                | '\u{2029}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Truncates `s` to at most `max_bytes` UTF-8 bytes without ever splitting a codepoint.
#[must_use]
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Sanitizes an opaque identifier (`notification_id`, `app_id`): strips forbidden chars,
/// trims surrounding whitespace, and truncates safely to `max_bytes` UTF-8 bytes.
#[must_use]
pub fn sanitize_notify_identifier(raw: &str, max_bytes: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&ch| !is_forbidden_notify_char(ch))
        .collect();
    truncate_utf8_bytes(cleaned.trim(), max_bytes)
        .trim_end()
        .to_owned()
}

/// Sanitizes a single-line human-readable label (`app_name`, `summary`): maps line/tab controls
/// to spaces, drops remaining control/bidi characters, collapses whitespace runs to a single
/// ASCII space, trims, and truncates safely to `max_bytes` UTF-8 bytes.
#[must_use]
pub fn sanitize_notify_label(raw: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    let mut prev_space = true;
    for ch in raw.chars() {
        let mapped = match ch {
            '\r' | '\n' | '\t' | '\u{2028}' | '\u{2029}' => Some(' '),
            c if is_forbidden_notify_char(c) => None,
            c if c.is_whitespace() => Some(' '),
            c => Some(c),
        };
        let Some(c) = mapped else {
            continue;
        };
        if c == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if out.len() + c.len_utf8() > max_bytes {
            break;
        }
        out.push(c);
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

fn validate_required_field(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), NotificationValidationError> {
    if value.len() > max_bytes {
        return Err(NotificationValidationError::FieldTooLong {
            field,
            max_bytes,
            actual_bytes: value.len(),
        });
    }
    if value.chars().any(is_forbidden_notify_char) {
        return Err(NotificationValidationError::ForbiddenControlChar { field });
    }
    if value.trim().is_empty() {
        return Err(NotificationValidationError::EmptyField { field });
    }
    Ok(())
}

fn validate_optional_field(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), NotificationValidationError> {
    if value.len() > max_bytes {
        return Err(NotificationValidationError::FieldTooLong {
            field,
            max_bytes,
            actual_bytes: value.len(),
        });
    }
    if value.chars().any(is_forbidden_notify_char) {
        return Err(NotificationValidationError::ForbiddenControlChar { field });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_notification_and_dismiss_pass_strict_validation() {
        let notif = DeviceNotification {
            notification_id: "com.tencent.xin:42".to_owned(),
            app_id: "com.tencent.xin".to_owned(),
            app_name: "微信".to_owned(),
            unread_count: Some(3),
            summary: Some("3 条新消息".to_owned()),
            kind: NotificationKind::AppBadge,
            timestamp_ms: 1_765_000_000_000,
        };
        assert!(notif.is_valid());
        assert_eq!(notif.validate(), Ok(()));

        let by_id = DeviceNotificationDismiss::by_id(
            "com.tencent.xin:42",
            Some("com.tencent.xin".to_owned()),
            1_765_000_000_500,
        );
        assert!(by_id.is_valid());

        let by_app = DeviceNotificationDismiss::by_app("com.tencent.xin", 1_765_000_000_600);
        assert!(by_app.is_valid());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn strict_validation_rejects_oversized_empty_and_control_chars() {
        let base = DeviceNotification {
            notification_id: "n-1".to_owned(),
            app_id: "com.example.app".to_owned(),
            app_name: "Slack".to_owned(),
            unread_count: Some(1),
            summary: Some("New alert".to_owned()),
            kind: NotificationKind::AppAlert,
            timestamp_ms: 100,
        };

        // Empty required fields
        assert_eq!(
            DeviceNotification {
                notification_id: "   ".to_owned(),
                ..base.clone()
            }
            .validate(),
            Err(NotificationValidationError::EmptyField {
                field: "notification_id"
            })
        );
        assert_eq!(
            DeviceNotification {
                app_id: String::new(),
                ..base.clone()
            }
            .validate(),
            Err(NotificationValidationError::EmptyField { field: "app_id" })
        );
        assert_eq!(
            DeviceNotification {
                app_name: "\u{0020}".to_owned(),
                ..base.clone()
            }
            .validate(),
            Err(NotificationValidationError::EmptyField { field: "app_name" })
        );

        // Oversized byte caps
        assert!(matches!(
            DeviceNotification {
                notification_id: "a".repeat(MAX_NOTIFICATION_ID_BYTES + 1),
                ..base.clone()
            }
            .validate(),
            Err(NotificationValidationError::FieldTooLong {
                field: "notification_id",
                ..
            })
        ));
        assert!(matches!(
            DeviceNotification {
                app_id: "b".repeat(MAX_NOTIFICATION_APP_ID_BYTES + 1),
                ..base.clone()
            }
            .validate(),
            Err(NotificationValidationError::FieldTooLong {
                field: "app_id",
                ..
            })
        ));
        assert!(matches!(
            DeviceNotification {
                app_name: "测".repeat(22), // 66 bytes > 64
                ..base.clone()
            }
            .validate(),
            Err(NotificationValidationError::FieldTooLong {
                field: "app_name",
                ..
            })
        ));
        assert!(matches!(
            DeviceNotification {
                summary: Some("x".repeat(MAX_NOTIFICATION_SUMMARY_BYTES + 1)),
                ..base.clone()
            }
            .validate(),
            Err(NotificationValidationError::FieldTooLong {
                field: "summary",
                ..
            })
        ));

        // Control chars, newlines, ANSI escapes, and Unicode bidi overrides
        for bad in [
            "ok\nline2",
            "ok\r\n",
            "ok\0null",
            "ok\x1b[31m",
            "ok\u{202E}spoof",
        ] {
            assert_eq!(
                DeviceNotification {
                    summary: Some(bad.to_owned()),
                    ..base.clone()
                }
                .validate(),
                Err(NotificationValidationError::ForbiddenControlChar { field: "summary" }),
                "expected rejection for {bad:?}"
            );
            assert_eq!(
                DeviceNotification {
                    app_name: bad.to_owned(),
                    ..base.clone()
                }
                .validate(),
                Err(NotificationValidationError::ForbiddenControlChar { field: "app_name" }),
                "expected rejection for {bad:?}"
            );
        }

        // Dismiss requires at least one non-empty valid target
        assert_eq!(
            DeviceNotificationDismiss::default().validate(),
            Err(NotificationValidationError::MissingDismissTarget)
        );
        assert_eq!(
            DeviceNotificationDismiss {
                notification_id: Some("bad\nid".to_owned()),
                app_id: None,
                timestamp_ms: 1,
            }
            .validate(),
            Err(NotificationValidationError::ForbiddenControlChar {
                field: "notification_id"
            })
        );
    }

    #[test]
    fn sanitization_truncates_utf8_safely_and_strips_controls() {
        let dirty = DeviceNotification {
            notification_id: format!(" id\0\n{} ", "a".repeat(200)),
            app_id: format!("com.example.\x1b{}", "z".repeat(200)),
            app_name: format!("  微信\n\t{}  ", "聊".repeat(30)),
            unread_count: Some(9),
            summary: Some(format!("第一行\r\n  第二行\u{202E}{}", "字".repeat(60))),
            kind: NotificationKind::TaskEvent,
            timestamp_ms: 42,
        };
        let clean = dirty.sanitized().expect("sanitized notification");
        assert!(clean.is_valid());
        assert!(clean.notification_id.len() <= MAX_NOTIFICATION_ID_BYTES);
        assert!(clean.app_id.len() <= MAX_NOTIFICATION_APP_ID_BYTES);
        assert!(clean.app_name.len() <= MAX_NOTIFICATION_APP_NAME_BYTES);
        assert!(clean.app_name.starts_with("微信 "));
        let summary = clean.summary.as_deref().expect("non-empty summary");
        assert!(summary.len() <= MAX_NOTIFICATION_SUMMARY_BYTES);
        assert!(summary.starts_with("第一行 第二行"));
        assert!(!summary.chars().any(is_forbidden_notify_char));

        // Whitespace-only summary normalizes to None.
        let empty_summary = DeviceNotification {
            notification_id: "id-1".to_owned(),
            app_id: "cli.task".to_owned(),
            app_name: "Build".to_owned(),
            unread_count: None,
            summary: Some("  \n\t\x1b  ".to_owned()),
            kind: NotificationKind::TaskEvent,
            timestamp_ms: 1,
        }
        .sanitized()
        .expect("valid after normalizing empty summary");
        assert_eq!(empty_summary.summary, None);

        // Dismiss sanitization drops empty target and keeps valid one.
        let dismiss = DeviceNotificationDismiss {
            notification_id: Some(" \n\0 ".to_owned()),
            app_id: Some(" com.slack.Slack\r\n ".to_owned()),
            timestamp_ms: 99,
        }
        .sanitized()
        .expect("sanitized dismiss");
        assert_eq!(dismiss.notification_id, None);
        assert_eq!(dismiss.app_id.as_deref(), Some("com.slack.Slack"));
    }
}
