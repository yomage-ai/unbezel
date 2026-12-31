//! Privacy-first, metadata-only local desktop app alert & badge watcher.
//!
//! Emits lightweight app-level notifications (`app_id`, `app_name`, optional `unread_count`)
//! without ever reading message bodies, notification banner text, `NotificationCenter` SQLite
//! databases, or chat window titles:
//! - **macOS**: observes `com.apple.dock` application tiles via Accessibility (`AXUIElement`)
//!   for `AXTitle`, `AXURL` (bundle identifier), and `AXStatusLabel`.
//! - **Windows**: listens for Win32 `SHELLHOOK` taskbar flashes (`HSHELL_FLASH`) on a hidden
//!   top-level window and resolves process metadata strictly from the executable image path
//!   (`QueryFullProcessImageNameW` + PE version metadata, never `GetWindowTextW`).
//! - **Linux / other platforms**: clean no-op stub.
//!
//! All OS-specific `unsafe` FFI lives inside `mac` and `win`; this module is 100% safe Rust.

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use crate::error::PlatformError;

/// Whether the current build target has a native local app-alert watcher backend.
pub const SUPPORTS_LOCAL_APP_ALERTS: bool = cfg!(any(target_os = "macos", target_os = "windows"));

/// Default polling interval for snapshot-based watchers (macOS Dock Accessibility).
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(1500);

/// Minimum allowed poll interval to prevent busy-spinning.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Default per-app debounce window suppressing rapid repeated alerts/flashes.
pub const DEFAULT_DEBOUNCE_WINDOW: Duration = Duration::from_secs(3);

/// Maximum UTF-8 byte length for a normalized `app_id`.
pub const MAX_APP_ID_BYTES: usize = 128;

/// Maximum UTF-8 byte length for a normalized `app_name`.
pub const MAX_APP_NAME_BYTES: usize = 64;

/// Returns `true` when the current platform implements native local app-alert watching.
#[must_use]
pub const fn supports_local_app_alerts() -> bool {
    SUPPORTS_LOCAL_APP_ALERTS
}

/// Classification of a locally observed desktop app alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocalAppAlertKind {
    /// Unread badge count or indicator on the app icon (e.g., macOS Dock `AXStatusLabel`).
    AppBadge,
    /// Taskbar flash / attention request without an unread count (e.g., Windows `HSHELL_FLASH`).
    AppAlert,
}

/// Privacy-safe, metadata-only event emitted by [`AppAlertWatcher`] or [`BadgeDiffTracker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalAppAlertEvent {
    /// An app received a new alert/badge or its unread count increased.
    Posted {
        /// Stable application identifier (macOS bundle ID or lowercase Windows `.exe` filename).
        app_id: String,
        /// Friendly application display name (never a chat window title or message body).
        app_name: String,
        /// Parsed numeric unread count when available (e.g., `Some(3)` for `"3"`, `"3 条"`, `"99+"`).
        unread_count: Option<u32>,
        /// Signal source classification.
        kind: LocalAppAlertKind,
    },
    /// A previously alerted/badged app cleared its badge or became foreground.
    Dismissed {
        /// Stable application identifier matching the prior [`Self::Posted`] event.
        app_id: String,
    },
}

/// Callback invoked whenever the local desktop app-alert watcher detects a state transition.
pub type AppAlertCallback = Arc<dyn Fn(LocalAppAlertEvent) + Send + Sync>;

/// Tuning parameters for [`AppAlertWatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppAlertWatcherConfig {
    /// Polling cadence for snapshot-based backends (macOS Dock Accessibility). Clamped to
    /// [`MIN_POLL_INTERVAL`] to guarantee zero busy-spinning.
    pub poll_interval: Duration,
    /// Per-app debounce window suppressing bursty repeated alerts/flashes.
    pub debounce_window: Duration,
}

impl Default for AppAlertWatcherConfig {
    fn default() -> Self {
        Self {
            poll_interval: DEFAULT_POLL_INTERVAL,
            debounce_window: DEFAULT_DEBOUNCE_WINDOW,
        }
    }
}

impl AppAlertWatcherConfig {
    /// Returns the poll interval clamped to at least [`MIN_POLL_INTERVAL`].
    #[must_use]
    pub fn effective_poll_interval(self) -> Duration {
        self.poll_interval.max(MIN_POLL_INTERVAL)
    }
}

/// Parsed representation of a raw Dock/app unread badge label (e.g., `"1"`, `"99+"`, `"•"`, `"3 条"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBadge {
    /// Extracted positive numeric unread count, or `None` for non-numeric indicators like `"•"`.
    pub unread_count: Option<u32>,
    /// Sanitized non-empty badge label text.
    pub label: String,
    /// `true` when the badge indicates an overflow cap such as `"99+"` or `"999+"`.
    pub is_overflow: bool,
}

/// Single Dock/badge item observation passed into [`BadgeDiffTracker::apply_badge_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppBadgeSample {
    /// Stable application identifier (bundle ID or fallback key).
    pub app_id: String,
    /// Friendly application display name.
    pub app_name: String,
    /// Raw unread badge label text (e.g., `"3"`, `"99+"`, `"•"`, `"3 条"`).
    pub status_label: String,
}

impl AppBadgeSample {
    /// Convenience constructor for tests and platform pollers.
    pub fn new(
        app_id: impl Into<String>,
        app_name: impl Into<String>,
        status_label: impl Into<String>,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            app_name: app_name.into(),
            status_label: status_label.into(),
        }
    }
}

/// Truncates a string to at most `max_bytes` along a valid UTF-8 character boundary.
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Strips control, line/paragraph separator, and bidi/BOM formatting characters and trims
/// surrounding whitespace.
fn clean_label_chars(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{2028}'
                        | '\u{2029}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{FEFF}'
                )
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Sanitizes an application identifier, stripping control characters and clamping to
/// [`MAX_APP_ID_BYTES`].
#[must_use]
pub fn sanitize_app_id(raw: &str) -> String {
    let cleaned = clean_label_chars(raw);
    truncate_utf8_bytes(&cleaned, MAX_APP_ID_BYTES).to_owned()
}

/// Sanitizes an application display name, stripping control characters, collapsing internal
/// whitespace, and clamping to [`MAX_APP_NAME_BYTES`].
#[must_use]
pub fn sanitize_app_name(raw: &str) -> String {
    let cleaned = clean_label_chars(raw);
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_utf8_bytes(&collapsed, MAX_APP_NAME_BYTES).to_owned()
}

/// Returns `true` when `(app_id, app_name)` refers to Unbezel itself and must be ignored.
#[must_use]
pub fn is_self_app(app_id: &str, app_name: &str) -> bool {
    let id = app_id.trim().to_ascii_lowercase();
    if matches!(
        id.as_str(),
        "com.yomage.unbezel"
            | "unbezel"
            | "unbezel.exe"
            | "unbezel-app"
            | "unbezel-app.exe"
            | "unbezel-cli"
            | "unbezel-cli.exe"
            | "unbezel-applier.exe"
            | "mac-dock:unbezel"
            | "mac-app:unbezel"
    ) || id.starts_with("com.yomage.unbezel.")
    {
        return true;
    }

    let name = app_name.trim().to_ascii_lowercase();
    matches!(name.as_str(), "unbezel" | "unbezel-app")
}

/// Converts ASCII or Unicode fullwidth digits (`０`..=`９`) into their ASCII digit value.
const fn digit_value(ch: char) -> Option<u32> {
    match ch {
        '0'..='9' => Some((ch as u32) - ('0' as u32)),
        '\u{FF10}'..='\u{FF19}' => Some((ch as u32) - ('\u{FF10}' as u32)),
        _ => None,
    }
}

/// Parses a raw Dock/app unread badge string into a [`ParsedBadge`].
///
/// Returns `None` when the label is empty/whitespace or explicitly represents zero unread items
/// (such as `"0"` or `"0 条"`).
///
/// Examples:
/// - `"1"` -> `Some(ParsedBadge { unread_count: Some(1), label: "1", is_overflow: false })`
/// - `"99+"` -> `Some(ParsedBadge { unread_count: Some(99), label: "99+", is_overflow: true })`
/// - `"1,234"` -> `Some(ParsedBadge { unread_count: Some(1234), label: "1,234", is_overflow: false })`
/// - `"3 条"` -> `Some(ParsedBadge { unread_count: Some(3), label: "3 条", is_overflow: false })`
/// - `"•"` -> `Some(ParsedBadge { unread_count: None, label: "•", is_overflow: false })`
#[must_use]
pub fn parse_badge_label(raw: &str) -> Option<ParsedBadge> {
    let label = clean_label_chars(raw);
    if label.is_empty() {
        return None;
    }

    let chars: Vec<char> = label.chars().collect();
    let Some(first_digit_idx) = chars.iter().position(|&c| digit_value(c).is_some()) else {
        return Some(ParsedBadge {
            unread_count: None,
            label,
            is_overflow: false,
        });
    };

    // Walk the first numeric group (allowing thousands separators flanked by digits).
    let mut value: u32 = 0;
    let mut idx = first_digit_idx;
    while idx < chars.len() {
        if let Some(d) = digit_value(chars[idx]) {
            value = value.saturating_mul(10).saturating_add(d);
            idx += 1;
        } else if matches!(chars[idx], ',' | '\u{00A0}' | '\u{202F}')
            && idx + 1 < chars.len()
            && digit_value(chars[idx + 1]).is_some()
        {
            idx += 1;
        } else {
            break;
        }
    }

    let tail = &chars[idx..];
    // Reject version/time/date-like multi-number strings (e.g. "1.2.3", "12:30", "2026-01") as
    // non-numeric indicator badges rather than misreporting an arbitrary prefix digit as a count.
    let has_other_digits = tail.iter().any(|&c| digit_value(c).is_some());
    let has_compound_sep = tail
        .first()
        .is_some_and(|&c| matches!(c, '.' | ':' | '-' | '/'));
    if has_other_digits || has_compound_sep {
        return Some(ParsedBadge {
            unread_count: None,
            label,
            is_overflow: false,
        });
    }

    let mut tail_idx = 0usize;
    let mut is_overflow = false;
    // Support compact `k`/`K` thousands notation like "1k" / "2k+".
    if tail.get(tail_idx).is_some_and(|&c| matches!(c, 'k' | 'K')) {
        let after_k = tail.get(tail_idx + 1).copied();
        if after_k.is_none_or(|c| c == '+' || c.is_whitespace()) {
            value = value.saturating_mul(1000);
            tail_idx += 1;
        }
    }
    if tail.get(tail_idx).copied() == Some('+') {
        is_overflow = true;
    }

    if value == 0 {
        return None;
    }

    Some(ParsedBadge {
        unread_count: Some(value),
        label,
        is_overflow,
    })
}

/// Derives a stable fallback macOS `app_id` when a Dock tile's `CFBundleIdentifier` is unavailable.
#[must_use]
pub fn fallback_mac_app_id(app_url: Option<&str>, app_name: &str) -> Option<String> {
    if let Some(url) = app_url {
        let trimmed = url.trim().trim_end_matches('/');
        if let Some(segment) = trimmed.rsplit('/').next() {
            let decoded = percent_decode_utf8(segment);
            let stem = decoded
                .strip_suffix(".app")
                .or_else(|| decoded.strip_suffix(".APP"))
                .unwrap_or(&decoded);
            let slug = normalize_id_slug(stem);
            if !slug.is_empty() {
                return Some(sanitize_app_id(&format!("mac-app:{slug}")));
            }
        }
    }

    let name_slug = normalize_id_slug(app_name);
    if name_slug.is_empty() {
        None
    } else {
        Some(sanitize_app_id(&format!("mac-dock:{name_slug}")))
    }
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn normalize_id_slug(raw: &str) -> String {
    let cleaned = clean_label_chars(raw);
    let mut out = String::with_capacity(cleaned.len());
    let mut prev_sep = false;
    for ch in cleaned.chars() {
        if ch.is_whitespace() || matches!(ch, '/' | '\\' | ':') {
            if !out.is_empty() && !prev_sep {
                out.push('-');
                prev_sep = true;
            }
        } else {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_sep = false;
        }
    }
    out.trim_matches('-').to_owned()
}

/// Maps a lowercase Windows executable filename (and optional PE `ProductName`/`FileDescription`)
/// to a clean user-facing app name. Never reads chat window titles.
#[must_use]
pub fn friendly_windows_app_name(exe_filename: &str, pe_description: Option<&str>) -> String {
    let lower = exe_filename.trim().to_ascii_lowercase();
    let known = match lower.as_str() {
        "wechat.exe" | "weixin.exe" => Some("微信"),
        "wxwork.exe" => Some("企业微信"),
        "qq.exe" => Some("QQ"),
        "tim.exe" => Some("TIM"),
        "feishu.exe" => Some("飞书"),
        "lark.exe" => Some("Lark"),
        "dingtalk.exe" => Some("钉钉"),
        "slack.exe" => Some("Slack"),
        "discord.exe" => Some("Discord"),
        "telegram.exe" => Some("Telegram"),
        "whatsapp.exe" => Some("WhatsApp"),
        "signal.exe" => Some("Signal"),
        "line.exe" => Some("LINE"),
        "teams.exe" | "ms-teams.exe" => Some("Microsoft Teams"),
        "outlook.exe" | "olk.exe" => Some("Outlook"),
        "thunderbird.exe" => Some("Thunderbird"),
        "zoom.exe" => Some("Zoom"),
        "wemeetapp.exe" => Some("腾讯会议"),
        "skype.exe" => Some("Skype"),
        "code.exe" => Some("VS Code"),
        "notion.exe" => Some("Notion"),
        "chrome.exe" => Some("Chrome"),
        "msedge.exe" => Some("Edge"),
        "firefox.exe" => Some("Firefox"),
        _ => None,
    };
    if let Some(name) = known {
        return name.to_owned();
    }

    if let Some(desc) = pe_description {
        let cleaned = sanitize_app_name(desc);
        if !cleaned.is_empty() && !cleaned.eq_ignore_ascii_case("electron") {
            return cleaned;
        }
    }

    // Fallback: humanize the executable stem (e.g., "my_chat-app.exe" -> "My Chat App").
    let stem = exe_filename
        .trim()
        .strip_suffix(".exe")
        .or_else(|| exe_filename.trim().strip_suffix(".EXE"))
        .unwrap_or_else(|| exe_filename.trim());
    let humanized = stem
        .split(['_', '-', '.'])
        .filter(|part| !part.is_empty())
        .map(title_case_token)
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned = sanitize_app_name(&humanized);
    if cleaned.is_empty() {
        sanitize_app_name(exe_filename)
    } else {
        cleaned
    }
}

fn title_case_token(token: &str) -> String {
    let mut chars = token.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if token.chars().all(|c| !c.is_ascii_lowercase()) && token.len() <= 5 {
        return token.to_owned();
    }
    let mut out = String::with_capacity(token.len());
    for upper in first.to_uppercase() {
        out.push(upper);
    }
    out.push_str(chars.as_str());
    out
}

/// Derives `(app_id, app_name)` from a full Windows executable path and optional PE description.
///
/// `app_id` is the sanitized lowercase executable filename (e.g., `"wechat.exe"`).
#[must_use]
pub fn derive_windows_app_identity(
    exe_path: &str,
    pe_description: Option<&str>,
) -> Option<(String, String)> {
    let trimmed = exe_path.trim().trim_start_matches(r"\\?\");
    let filename = trimmed.rsplit(['\\', '/']).next()?.trim();
    if filename.is_empty() {
        return None;
    }
    let app_id = sanitize_app_id(&filename.to_ascii_lowercase());
    if app_id.is_empty() {
        return None;
    }
    let app_name = friendly_windows_app_name(filename, pe_description);
    if app_name.is_empty() {
        return None;
    }
    Some((app_id, app_name))
}

#[derive(Debug, Clone)]
struct TrackedBadgeEntry {
    app_name: String,
    emitted_badge: ParsedBadge,
    last_posted_at: Option<Instant>,
}

#[derive(Debug, Clone)]
struct TrackedFlashEntry {
    last_posted_at: Instant,
}

/// Pure, cross-platform state-diff, debounce, and self-filtering engine for local desktop alerts.
///
/// Used by both:
/// - Snapshot-based badge watchers (macOS Dock Accessibility via [`Self::apply_badge_snapshot`]),
/// - Event-based taskbar flash watchers (Windows `HSHELL_FLASH` via [`Self::record_flash`] and
///   [`Self::record_app_activated`]).
#[derive(Debug, Clone)]
pub struct BadgeDiffTracker {
    debounce_window: Duration,
    self_app_id: Option<String>,
    initialized: bool,
    badges: BTreeMap<String, TrackedBadgeEntry>,
    flashes: HashMap<String, TrackedFlashEntry>,
}

impl Default for BadgeDiffTracker {
    fn default() -> Self {
        Self::new(DEFAULT_DEBOUNCE_WINDOW)
    }
}

impl BadgeDiffTracker {
    /// Creates a new tracker with the given per-app debounce window.
    #[must_use]
    pub fn new(debounce_window: Duration) -> Self {
        Self {
            debounce_window,
            self_app_id: None,
            initialized: false,
            badges: BTreeMap::new(),
            flashes: HashMap::new(),
        }
    }

    /// Registers an additional runtime `app_id` (such as the current process's macOS bundle ID)
    /// to filter out alongside the built-in Unbezel identifiers.
    #[must_use]
    pub fn with_self_app_id(mut self, app_id: impl Into<String>) -> Self {
        let cleaned = sanitize_app_id(&app_id.into()).to_ascii_lowercase();
        if !cleaned.is_empty() {
            self.self_app_id = Some(cleaned);
        }
        self
    }

    /// Returns `true` once the initial baseline snapshot has been ingested.
    #[must_use]
    pub const fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Returns the total number of currently tracked badged/flashing apps.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.badges.len() + self.flashes.len()
    }

    /// Returns `true` if `app_id` is currently tracked as badged or flashing.
    #[must_use]
    pub fn is_active(&self, app_id: &str) -> bool {
        let key = sanitize_app_id(app_id);
        self.badges.contains_key(&key) || self.flashes.contains_key(&key)
    }

    /// Returns the configured debounce window.
    #[must_use]
    pub const fn debounce_window(&self) -> Duration {
        self.debounce_window
    }

    fn matches_self(&self, app_id: &str, app_name: &str) -> bool {
        if is_self_app(app_id, app_name) {
            return true;
        }
        self.self_app_id
            .as_deref()
            .is_some_and(|self_id| app_id.eq_ignore_ascii_case(self_id))
    }

    /// Applies a complete snapshot of currently badged apps and returns the emitted diff events.
    ///
    /// Rules:
    /// - The very first snapshot seeds the baseline without emitting any events (no startup spam).
    /// - Unbezel itself and empty/`"0"` badges are ignored.
    /// - Absent -> present emits [`LocalAppAlertEvent::Posted`].
    /// - Count increase, overflow transition (`"99"` -> `"99+"`), or non-numeric label change
    ///   emits [`LocalAppAlertEvent::Posted`], subject to `debounce_window` (deferred updates
    ///   coalesce cleanly and emit once the debounce window elapses).
    /// - Count decrease silently lowers the baseline so subsequent increases re-trigger.
    /// - Present -> absent immediately emits [`LocalAppAlertEvent::Dismissed`].
    pub fn apply_badge_snapshot(
        &mut self,
        samples: &[AppBadgeSample],
        now: Instant,
    ) -> Vec<LocalAppAlertEvent> {
        let mut current: BTreeMap<String, (String, ParsedBadge)> = BTreeMap::new();
        for sample in samples {
            let app_id = sanitize_app_id(&sample.app_id);
            let app_name = sanitize_app_name(&sample.app_name);
            if app_id.is_empty() || self.matches_self(&app_id, &app_name) {
                continue;
            }
            let Some(parsed) = parse_badge_label(&sample.status_label) else {
                continue;
            };
            let display_name = if app_name.is_empty() {
                app_id.clone()
            } else {
                app_name
            };

            current
                .entry(app_id)
                .and_modify(|existing| {
                    if should_prefer_sample(&existing.1, &parsed) {
                        *existing = (display_name.clone(), parsed.clone());
                    }
                })
                .or_insert((display_name, parsed));
        }

        if !self.initialized {
            self.initialized = true;
            for (app_id, (app_name, badge)) in current {
                self.badges.insert(
                    app_id,
                    TrackedBadgeEntry {
                        app_name,
                        emitted_badge: badge,
                        last_posted_at: None,
                    },
                );
            }
            return Vec::new();
        }

        let mut events = Vec::new();

        // 1. Emit Dismissed immediately for any previously badged app whose badge vanished.
        let disappeared: Vec<String> = self
            .badges
            .keys()
            .filter(|id| !current.contains_key(*id))
            .cloned()
            .collect();
        for app_id in disappeared {
            self.badges.remove(&app_id);
            events.push(LocalAppAlertEvent::Dismissed { app_id });
        }

        // 2. Diff newly badged and updated apps in deterministic key order.
        for (app_id, (app_name, next_badge)) in current {
            match self.badges.get_mut(&app_id) {
                None => {
                    events.push(LocalAppAlertEvent::Posted {
                        app_id: app_id.clone(),
                        app_name: app_name.clone(),
                        unread_count: next_badge.unread_count,
                        kind: LocalAppAlertKind::AppBadge,
                    });
                    self.badges.insert(
                        app_id,
                        TrackedBadgeEntry {
                            app_name,
                            emitted_badge: next_badge,
                            last_posted_at: Some(now),
                        },
                    );
                }
                Some(entry) => {
                    entry.app_name.clone_from(&app_name);
                    match classify_badge_transition(&entry.emitted_badge, &next_badge) {
                        BadgeTransition::Unchanged => {}
                        BadgeTransition::Decreased => {
                            // Lower baseline silently so future new messages trigger Posted again.
                            entry.emitted_badge = next_badge;
                        }
                        BadgeTransition::Alert => {
                            let within_debounce = entry.last_posted_at.is_some_and(|prev| {
                                !self.debounce_window.is_zero()
                                    && now.saturating_duration_since(prev) < self.debounce_window
                            });
                            if !within_debounce {
                                events.push(LocalAppAlertEvent::Posted {
                                    app_id: app_id.clone(),
                                    app_name,
                                    unread_count: next_badge.unread_count,
                                    kind: LocalAppAlertKind::AppBadge,
                                });
                                entry.emitted_badge = next_badge;
                                entry.last_posted_at = Some(now);
                            }
                            // When suppressed by debounce, leave `entry.emitted_badge` at the last
                            // emitted value so the next poll after `debounce_window` coalesces and
                            // delivers the latest converged count.
                        }
                    }
                }
            }
        }

        events
    }

    /// Records a taskbar flash / attention signal for an app (Windows `HSHELL_FLASH`).
    ///
    /// Self apps are ignored; repeated flashes for the same `app_id` within `debounce_window` are
    /// suppressed while keeping the app marked active for later foreground dismissal.
    pub fn record_flash(
        &mut self,
        app_id: &str,
        app_name: &str,
        now: Instant,
    ) -> Option<LocalAppAlertEvent> {
        let app_id = sanitize_app_id(app_id);
        let app_name = sanitize_app_name(app_name);
        if app_id.is_empty() || self.matches_self(&app_id, &app_name) {
            return None;
        }
        let display_name = if app_name.is_empty() {
            app_id.clone()
        } else {
            app_name
        };

        if let Some(existing) = self.flashes.get(&app_id)
            && !self.debounce_window.is_zero()
            && now.saturating_duration_since(existing.last_posted_at) < self.debounce_window
        {
            return None;
        }

        self.flashes.insert(
            app_id.clone(),
            TrackedFlashEntry {
                last_posted_at: now,
            },
        );
        Some(LocalAppAlertEvent::Posted {
            app_id,
            app_name: display_name,
            unread_count: None,
            kind: LocalAppAlertKind::AppAlert,
        })
    }

    /// Records that `app_id` became the foreground/active app (or its flashing window closed),
    /// emitting [`LocalAppAlertEvent::Dismissed`] if it had an active flash alert.
    pub fn record_app_activated(&mut self, app_id: &str) -> Option<LocalAppAlertEvent> {
        let app_id = sanitize_app_id(app_id);
        if app_id.is_empty() {
            return None;
        }
        if self.flashes.remove(&app_id).is_some() {
            Some(LocalAppAlertEvent::Dismissed { app_id })
        } else {
            None
        }
    }

    /// Alias for dismissing an active flash alert when its window closes or loses alert state.
    pub fn record_app_dismissed(&mut self, app_id: &str) -> Option<LocalAppAlertEvent> {
        self.record_app_activated(app_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BadgeTransition {
    Unchanged,
    Decreased,
    Alert,
}

fn classify_badge_transition(old: &ParsedBadge, new: &ParsedBadge) -> BadgeTransition {
    match (old.unread_count, new.unread_count) {
        (Some(old_n), Some(new_n)) => {
            if new_n > old_n || (new_n == old_n && !old.is_overflow && new.is_overflow) {
                BadgeTransition::Alert
            } else if new_n < old_n || (new_n == old_n && old.is_overflow && !new.is_overflow) {
                BadgeTransition::Decreased
            } else {
                BadgeTransition::Unchanged
            }
        }
        (None, Some(_)) | (Some(_), None) => BadgeTransition::Alert,
        (None, None) => {
            if old.label == new.label {
                BadgeTransition::Unchanged
            } else {
                BadgeTransition::Alert
            }
        }
    }
}

fn should_prefer_sample(existing: &ParsedBadge, candidate: &ParsedBadge) -> bool {
    match (existing.unread_count, candidate.unread_count) {
        (Some(a), Some(b)) => b > a || (b == a && !existing.is_overflow && candidate.is_overflow),
        (None, Some(_)) => true,
        _ => false,
    }
}

enum WatcherBackend {
    #[cfg(target_os = "macos")]
    Mac(crate::mac::app_alert::MacAppAlertWatcher),
    #[cfg(target_os = "windows")]
    Win(crate::win::app_alert::WinAppAlertWatcher),
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    Noop {
        // Kept alive until `stop()` / `Drop` so channel receivers observe `Empty` while active.
        keep_callback: Option<AppAlertCallback>,
    },
}

impl fmt::Debug for WatcherBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(target_os = "macos")]
            Self::Mac(inner) => f.debug_tuple("Mac").field(inner).finish(),
            #[cfg(target_os = "windows")]
            Self::Win(inner) => f.debug_tuple("Win").field(inner).finish(),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            Self::Noop { keep_callback } => f
                .debug_struct("Noop")
                .field("has_callback", &keep_callback.is_some())
                .finish(),
        }
    }
}

impl WatcherBackend {
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows")),
        allow(clippy::unnecessary_wraps)
    )]
    fn start(
        config: AppAlertWatcherConfig,
        callback: AppAlertCallback,
    ) -> Result<Self, PlatformError> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self::Mac(crate::mac::app_alert::MacAppAlertWatcher::start(
                config, callback,
            )?))
        }
        #[cfg(target_os = "windows")]
        {
            Ok(Self::Win(crate::win::app_alert::WinAppAlertWatcher::start(
                config, callback,
            )?))
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = config;
            Ok(Self::Noop {
                keep_callback: Some(callback),
            })
        }
    }

    fn stop(&mut self) {
        match self {
            #[cfg(target_os = "macos")]
            Self::Mac(inner) => inner.stop(),
            #[cfg(target_os = "windows")]
            Self::Win(inner) => inner.stop(),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            Self::Noop { keep_callback } => {
                *keep_callback = None;
            }
        }
    }

    fn is_running(&self) -> bool {
        match self {
            #[cfg(target_os = "macos")]
            Self::Mac(inner) => inner.is_running(),
            #[cfg(target_os = "windows")]
            Self::Win(inner) => inner.is_running(),
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            Self::Noop { .. } => false,
        }
    }

    const fn name(&self) -> &'static str {
        match self {
            #[cfg(target_os = "macos")]
            Self::Mac(_) => "macos-dock-ax",
            #[cfg(target_os = "windows")]
            Self::Win(_) => "windows-shell-hook",
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            Self::Noop { .. } => "noop",
        }
    }
}

/// RAII background watcher emitting metadata-only [`LocalAppAlertEvent`] updates.
///
/// Stopping is idempotent and guaranteed on `Drop`, joining the background watcher thread cleanly
/// without ever panicking or unwrapping locks during unwinding.
pub struct AppAlertWatcher {
    backend: WatcherBackend,
}

impl fmt::Debug for AppAlertWatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppAlertWatcher")
            .field("backend", &self.backend)
            .field("running", &self.is_running())
            .finish()
    }
}

impl AppAlertWatcher {
    /// Starts the platform app-alert watcher with default configuration and bounded channel delivery.
    pub fn start() -> Result<(Self, mpsc::Receiver<LocalAppAlertEvent>), PlatformError> {
        Self::start_with_config(AppAlertWatcherConfig::default())
    }

    /// Starts the platform app-alert watcher with custom configuration and bounded channel delivery.
    pub fn start_with_config(
        config: AppAlertWatcherConfig,
    ) -> Result<(Self, mpsc::Receiver<LocalAppAlertEvent>), PlatformError> {
        let (tx, rx) = mpsc::sync_channel(128);
        let callback: AppAlertCallback = Arc::new(move |event| {
            let _ = tx.try_send(event);
        });
        let watcher = Self::start_with_callback(config, callback)?;
        Ok((watcher, rx))
    }

    /// Starts the platform app-alert watcher delivering events directly to `callback`.
    pub fn start_with_callback(
        config: AppAlertWatcherConfig,
        callback: AppAlertCallback,
    ) -> Result<Self, PlatformError> {
        let backend = WatcherBackend::start(config, callback)?;
        Ok(Self { backend })
    }

    /// Stops the background watcher and joins its worker thread cleanly (idempotent).
    pub fn stop(&mut self) {
        self.backend.stop();
    }

    /// Returns `true` while the background OS watcher thread is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.backend.is_running()
    }

    /// Returns a human-readable identifier for the active OS backend.
    #[must_use]
    pub const fn backend_name(&self) -> &'static str {
        self.backend.name()
    }
}

impl Drop for AppAlertWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_badge(raw: &str, count: Option<u32>, label: &str, is_overflow: bool) {
        assert_eq!(
            parse_badge_label(raw),
            Some(ParsedBadge {
                unread_count: count,
                label: label.to_owned(),
                is_overflow,
            }),
            "unexpected parse result for {raw:?}"
        );
    }

    #[test]
    fn parse_badge_label_handles_numeric_overflow_localized_and_symbols() {
        for empty in ["", "   \t\n ", "0", "0 条", "０"] {
            assert_eq!(
                parse_badge_label(empty),
                None,
                "expected None for {empty:?}"
            );
        }

        assert_badge("1", Some(1), "1", false);
        assert_badge("99+", Some(99), "99+", true);
        assert_badge("999+", Some(999), "999+", true);
        assert_badge("1,234", Some(1234), "1,234", false);
        assert_badge("3 条", Some(3), "3 条", false);
        assert_badge("12条未读", Some(12), "12条未读", false);
        assert_badge("３ 条", Some(3), "３ 条", false);
        assert_badge("2k+", Some(2000), "2k+", true);
        assert_badge("•", None, "•", false);
        assert_badge("!", None, "!", false);
        assert_badge("\u{200E}7\u{200F}", Some(7), "7", false);
        // Compound version/time strings stay non-numeric rather than misparsing prefix digits.
        assert_badge("1.2.3", None, "1.2.3", false);
        // Huge numbers saturate cleanly without panicking.
        assert_badge(
            "999999999999999999999",
            Some(u32::MAX),
            "999999999999999999999",
            false,
        );
    }

    #[test]
    fn self_filtering_ignores_unbezel_variants_and_custom_self_id() {
        assert!(is_self_app("com.yomage.unbezel", "Unbezel"));
        assert!(is_self_app("com.yomage.unbezel.dev", "Other"));
        assert!(is_self_app("unbezel-app.exe", "Something"));
        assert!(is_self_app("UNBEZEL.EXE", "Unbezel"));
        assert!(is_self_app("mac-dock:unbezel", "Unbezel"));
        assert!(is_self_app("custom.id", "Unbezel"));
        assert!(!is_self_app("com.tencent.xinWeChat", "WeChat"));
        assert!(!is_self_app("slack.exe", "Slack"));

        let mut tracker =
            BadgeDiffTracker::new(Duration::from_secs(3)).with_self_app_id("com.custom.self");
        let t0 = Instant::now();
        assert!(tracker.apply_badge_snapshot(&[], t0).is_empty());

        let events = tracker.apply_badge_snapshot(
            &[
                AppBadgeSample::new("com.yomage.unbezel", "Unbezel", "3"),
                AppBadgeSample::new("com.custom.self", "Custom", "1"),
                AppBadgeSample::new("com.tinyspeck.slackmacgap", "Slack", "2"),
            ],
            t0 + Duration::from_secs(2),
        );
        assert_eq!(
            events,
            vec![LocalAppAlertEvent::Posted {
                app_id: "com.tinyspeck.slackmacgap".to_owned(),
                app_name: "Slack".to_owned(),
                unread_count: Some(2),
                kind: LocalAppAlertKind::AppBadge,
            }]
        );
        assert_eq!(
            tracker.record_flash("unbezel-app.exe", "Unbezel", t0 + Duration::from_secs(3)),
            None
        );
        assert_eq!(
            tracker.record_flash("com.custom.self", "Custom", t0 + Duration::from_secs(3)),
            None
        );
    }

    #[test]
    fn badge_diff_skips_startup_snapshot_and_debounces_burst_increases() {
        let mut tracker = BadgeDiffTracker::new(Duration::from_secs(3));
        let t0 = Instant::now();
        let wechat = AppBadgeSample::new("com.tencent.xinWeChat", "微信", "5");
        let mail = AppBadgeSample::new("com.apple.mail", "Mail", "2");

        // Startup baseline: pre-existing badges must NOT spam Posted events.
        assert!(
            tracker
                .apply_badge_snapshot(&[wechat.clone(), mail.clone()], t0)
                .is_empty()
        );
        assert!(tracker.is_initialized());
        assert_eq!(tracker.active_count(), 2);

        // Unchanged poll emits nothing.
        assert!(
            tracker
                .apply_badge_snapshot(&[wechat.clone(), mail.clone()], t0 + Duration::from_secs(2))
                .is_empty()
        );

        // New badged app (absent -> present) emits Posted immediately.
        let slack_1 = AppBadgeSample::new("com.tinyspeck.slackmacgap", "Slack", "1");
        assert_eq!(
            tracker.apply_badge_snapshot(
                &[wechat.clone(), mail.clone(), slack_1],
                t0 + Duration::from_secs(4),
            ),
            vec![LocalAppAlertEvent::Posted {
                app_id: "com.tinyspeck.slackmacgap".to_owned(),
                app_name: "Slack".to_owned(),
                unread_count: Some(1),
                kind: LocalAppAlertKind::AppBadge,
            }]
        );

        // Burst increase within debounce window (1.5s < 3s) is deferred without losing the update.
        let slack_4 = AppBadgeSample::new("com.tinyspeck.slackmacgap", "Slack", "4");
        assert!(
            tracker
                .apply_badge_snapshot(
                    &[wechat.clone(), mail.clone(), slack_4.clone()],
                    t0 + Duration::from_millis(5500),
                )
                .is_empty()
        );

        // Once debounce window elapses (>= 3s after t0+4s), the converged count (4) emits.
        assert_eq!(
            tracker.apply_badge_snapshot(&[wechat, mail, slack_4], t0 + Duration::from_secs(7),),
            vec![LocalAppAlertEvent::Posted {
                app_id: "com.tinyspeck.slackmacgap".to_owned(),
                app_name: "Slack".to_owned(),
                unread_count: Some(4),
                kind: LocalAppAlertKind::AppBadge,
            }]
        );
    }

    #[test]
    fn badge_diff_lowers_baseline_on_decrease_and_emits_immediate_dismissals() {
        let mut tracker = BadgeDiffTracker::new(Duration::from_secs(3));
        let t0 = Instant::now();
        let wechat = AppBadgeSample::new("com.tencent.xinWeChat", "微信", "5");
        let mail = AppBadgeSample::new("com.apple.mail", "Mail", "2");
        let slack_4 = AppBadgeSample::new("com.tinyspeck.slackmacgap", "Slack", "4");
        assert!(
            tracker
                .apply_badge_snapshot(&[wechat.clone(), mail.clone(), slack_4], t0)
                .is_empty()
        );

        // Count decrease (4 -> 2) emits nothing, but lowers baseline so 2 -> 3 alerts again.
        let slack_2 = AppBadgeSample::new("com.tinyspeck.slackmacgap", "Slack", "2");
        assert!(
            tracker
                .apply_badge_snapshot(
                    &[wechat.clone(), mail.clone(), slack_2],
                    t0 + Duration::from_secs(2),
                )
                .is_empty()
        );

        let slack_3 = AppBadgeSample::new("com.tinyspeck.slackmacgap", "Slack", "3 条");
        assert_eq!(
            tracker.apply_badge_snapshot(
                &[wechat, mail.clone(), slack_3],
                t0 + Duration::from_secs(3),
            ),
            vec![LocalAppAlertEvent::Posted {
                app_id: "com.tinyspeck.slackmacgap".to_owned(),
                app_name: "Slack".to_owned(),
                unread_count: Some(3),
                kind: LocalAppAlertKind::AppBadge,
            }]
        );

        // Disappearance emits Dismissed immediately (never delayed by debounce).
        assert_eq!(
            tracker.apply_badge_snapshot(&[mail], t0 + Duration::from_millis(3500)),
            vec![
                LocalAppAlertEvent::Dismissed {
                    app_id: "com.tencent.xinWeChat".to_owned(),
                },
                LocalAppAlertEvent::Dismissed {
                    app_id: "com.tinyspeck.slackmacgap".to_owned(),
                },
            ]
        );
        assert_eq!(tracker.active_count(), 1);
    }

    #[test]
    fn badge_diff_deduplicates_duplicate_app_entries_in_single_snapshot() {
        let mut tracker = BadgeDiffTracker::new(Duration::ZERO);
        let t0 = Instant::now();
        assert!(tracker.apply_badge_snapshot(&[], t0).is_empty());

        let events = tracker.apply_badge_snapshot(
            &[
                AppBadgeSample::new("com.tinyspeck.slackmacgap", "Slack", "•"),
                AppBadgeSample::new("com.tinyspeck.slackmacgap", "Slack", "2"),
                AppBadgeSample::new("com.tinyspeck.slackmacgap", "Slack", "5"),
            ],
            t0 + Duration::from_secs(1),
        );
        assert_eq!(
            events,
            vec![LocalAppAlertEvent::Posted {
                app_id: "com.tinyspeck.slackmacgap".to_owned(),
                app_name: "Slack".to_owned(),
                unread_count: Some(5),
                kind: LocalAppAlertKind::AppBadge,
            }]
        );
    }

    #[test]
    fn badge_diff_handles_non_numeric_labels_and_overflow_transitions() {
        let mut tracker = BadgeDiffTracker::new(Duration::ZERO);
        let t0 = Instant::now();
        assert!(tracker.apply_badge_snapshot(&[], t0).is_empty());

        // Non-numeric badge absent -> "•"
        assert_eq!(
            tracker.apply_badge_snapshot(
                &[AppBadgeSample::new("com.example.chat", "Chat", "•")],
                t0 + Duration::from_secs(1),
            ),
            vec![LocalAppAlertEvent::Posted {
                app_id: "com.example.chat".to_owned(),
                app_name: "Chat".to_owned(),
                unread_count: None,
                kind: LocalAppAlertKind::AppBadge,
            }]
        );

        // Same non-numeric badge does not re-emit.
        assert!(
            tracker
                .apply_badge_snapshot(
                    &[AppBadgeSample::new("com.example.chat", "Chat", "•")],
                    t0 + Duration::from_secs(2),
                )
                .is_empty()
        );

        // Non-numeric label change ("•" -> "!") emits Posted.
        assert_eq!(
            tracker.apply_badge_snapshot(
                &[AppBadgeSample::new("com.example.chat", "Chat", "!")],
                t0 + Duration::from_secs(3),
            ),
            vec![LocalAppAlertEvent::Posted {
                app_id: "com.example.chat".to_owned(),
                app_name: "Chat".to_owned(),
                unread_count: None,
                kind: LocalAppAlertKind::AppBadge,
            }]
        );

        // Numeric overflow transition ("99" -> "99+") emits Posted; steady "99+" does not.
        assert_eq!(
            tracker.apply_badge_snapshot(
                &[AppBadgeSample::new("com.example.chat", "Chat", "99")],
                t0 + Duration::from_secs(4),
            ),
            vec![LocalAppAlertEvent::Posted {
                app_id: "com.example.chat".to_owned(),
                app_name: "Chat".to_owned(),
                unread_count: Some(99),
                kind: LocalAppAlertKind::AppBadge,
            }]
        );
        assert_eq!(
            tracker.apply_badge_snapshot(
                &[AppBadgeSample::new("com.example.chat", "Chat", "99+")],
                t0 + Duration::from_secs(5),
            ),
            vec![LocalAppAlertEvent::Posted {
                app_id: "com.example.chat".to_owned(),
                app_name: "Chat".to_owned(),
                unread_count: Some(99),
                kind: LocalAppAlertKind::AppBadge,
            }]
        );
        assert!(
            tracker
                .apply_badge_snapshot(
                    &[AppBadgeSample::new("com.example.chat", "Chat", "99+")],
                    t0 + Duration::from_secs(6),
                )
                .is_empty()
        );
    }

    #[test]
    fn windows_flash_debounces_and_dismisses_on_activation() {
        let mut tracker = BadgeDiffTracker::new(Duration::from_secs(3));
        let t0 = Instant::now();

        let first = tracker.record_flash("wechat.exe", "微信", t0);
        assert_eq!(
            first,
            Some(LocalAppAlertEvent::Posted {
                app_id: "wechat.exe".to_owned(),
                app_name: "微信".to_owned(),
                unread_count: None,
                kind: LocalAppAlertKind::AppAlert,
            })
        );
        assert!(tracker.is_active("wechat.exe"));

        // Repeated flashes within 3s are debounced.
        assert_eq!(
            tracker.record_flash("wechat.exe", "微信", t0 + Duration::from_millis(500)),
            None
        );
        assert_eq!(
            tracker.record_flash("wechat.exe", "微信", t0 + Duration::from_millis(2999)),
            None
        );

        // Flash after 3s window emits again.
        assert_eq!(
            tracker.record_flash("wechat.exe", "微信", t0 + Duration::from_secs(3)),
            Some(LocalAppAlertEvent::Posted {
                app_id: "wechat.exe".to_owned(),
                app_name: "微信".to_owned(),
                unread_count: None,
                kind: LocalAppAlertKind::AppAlert,
            })
        );

        // Activation dismisses and clears active tracking; duplicate activation is a no-op.
        assert_eq!(
            tracker.record_app_activated("wechat.exe"),
            Some(LocalAppAlertEvent::Dismissed {
                app_id: "wechat.exe".to_owned(),
            })
        );
        assert!(!tracker.is_active("wechat.exe"));
        assert_eq!(tracker.record_app_activated("wechat.exe"), None);

        // New flash after dismissal fires immediately without waiting for old debounce window.
        assert_eq!(
            tracker.record_flash("wechat.exe", "微信", t0 + Duration::from_millis(3200)),
            Some(LocalAppAlertEvent::Posted {
                app_id: "wechat.exe".to_owned(),
                app_name: "微信".to_owned(),
                unread_count: None,
                kind: LocalAppAlertKind::AppAlert,
            })
        );
    }

    #[test]
    fn windows_identity_and_mac_fallback_are_clean_and_bounded() {
        assert_eq!(
            derive_windows_app_identity(r"C:\Program Files\Tencent\WeChat\WeChat.exe", None),
            Some(("wechat.exe".to_owned(), "微信".to_owned()))
        );
        assert_eq!(
            derive_windows_app_identity(
                r"\\?\C:\Users\alice\AppData\Local\Discord\Discord.exe",
                Some("Discord")
            ),
            Some(("discord.exe".to_owned(), "Discord".to_owned()))
        );
        assert_eq!(
            derive_windows_app_identity(r"D:\Apps\acme_messenger.exe", Some("Acme Messenger")),
            Some(("acme_messenger.exe".to_owned(), "Acme Messenger".to_owned()))
        );
        assert_eq!(
            derive_windows_app_identity(r"D:\Apps\my_custom-chat.exe", None),
            Some(("my_custom-chat.exe".to_owned(), "My Custom Chat".to_owned()))
        );
        // Generic "Electron" PE descriptions fall back to the humanized exe stem.
        assert_eq!(
            derive_windows_app_identity(r"D:\Apps\mattermost.exe", Some("Electron")),
            Some(("mattermost.exe".to_owned(), "Mattermost".to_owned()))
        );

        assert_eq!(
            fallback_mac_app_id(
                Some("file:///Applications/Visual%20Studio%20Code.app/"),
                "Code"
            ),
            Some("mac-app:visual-studio-code".to_owned())
        );
        assert_eq!(
            fallback_mac_app_id(None, "微信"),
            Some("mac-dock:微信".to_owned())
        );

        // Byte caps and control / line-separator / bidi char stripping.
        let long_id = format!("\x07{}", "a".repeat(200));
        assert_eq!(sanitize_app_id(&long_id).len(), MAX_APP_ID_BYTES);
        assert_eq!(
            sanitize_app_id("com.example\u{2028}.chat\u{2029}\u{202E}"),
            "com.example.chat"
        );
        assert_eq!(
            sanitize_app_name("Chat\u{2028}App\u{2029}\u{200E}"),
            "ChatApp"
        );
        let long_cjk = "消息".repeat(40);
        assert!(sanitize_app_name(&long_cjk).len() <= MAX_APP_NAME_BYTES);
    }
}
