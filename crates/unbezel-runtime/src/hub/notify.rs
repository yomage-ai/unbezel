//! Privacy-first, metadata-only cross-device notification routing, `PeerRelation::Personal`
//! enforcement, per-peer rate limiting, and short-window deduplication for [`DeskHubRuntime`].
//!
//! Invariants:
//! - Strictly `PeerRelation::Personal` + `DeviceMode::Personal` on both send and receive.
//! - Strictly gated on [`DEVICE_NOTIFY_CAP_PROBE`] before sending any wire frame.
//! - Strictly in-memory: never persists notifications to disk and never logs raw summaries or
//!   application names into persistent logs or `diag_bundle`.
//! - Strictly non-blocking best-effort Lane-2 delivery preserving control-queue headroom so
//!   notification bursts can never block input hot paths or trigger backpressure disconnects.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use unbezel_proto::{
    ControlMessage, DEVICE_NOTIFY_CAP_PROBE, DenialReason, DeviceId, DeviceMode,
    DeviceNotification, DeviceNotificationDismiss, NotificationKind, PeerRelation,
};

use super::{DeskHubRuntime, HubNotification, now_epoch_ms};

/// Re-exported capability probe string for peer notification negotiation.
pub(super) const NOTIFY_CAP_PROBE: &str = DEVICE_NOTIFY_CAP_PROBE;

/// Maximum notification burst accepted per peer direction before sustained rate limiting applies.
pub(super) const NOTIFY_BURST_CAP: f64 = 16.0;
/// Sustained notification refill rate per second per peer direction.
pub(super) const NOTIFY_REFILL_PER_SEC: f64 = 4.0;

/// Maximum dismissal burst accepted per peer direction before sustained rate limiting applies.
pub(super) const DISMISS_BURST_CAP: f64 = 32.0;
/// Sustained dismissal refill rate per second per peer direction.
pub(super) const DISMISS_REFILL_PER_SEC: f64 = 8.0;

/// Short window within which identical `(app_id, notification_id)` metadata payloads are
/// suppressed as duplicates without consuming user attention.
pub(super) const NOTIFY_DEDUP_WINDOW: Duration = Duration::from_secs(2);

/// Upper bound on tracked dedup keys per peer direction so adversarial random-ID floods cannot
/// grow heap usage unboundedly.
pub(super) const MAX_NOTIFY_DEDUP_ENTRIES: usize = 64;

/// Decision returned by [`PeerNotifyGate`] for a notification or dismissal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NotifyGateDecision {
    Allow,
    Duplicate,
    RateLimited,
}

#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: f64,
    capacity: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(capacity: f64, refill_per_sec: f64, now: Instant) -> Self {
        Self {
            tokens: capacity,
            capacity,
            refill_per_sec,
            last_refill: now,
        }
    }

    fn try_consume(&mut self, now: Instant) -> bool {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
            self.last_refill = now;
        }
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DedupFingerprint {
    app_name: String,
    unread_count: Option<u32>,
    summary: Option<String>,
    kind: NotificationKind,
}

impl DedupFingerprint {
    fn from_notification(n: &DeviceNotification) -> Self {
        Self {
            app_name: n.app_name.clone(),
            unread_count: n.unread_count,
            summary: n.summary.clone(),
            kind: n.kind,
        }
    }
}

#[derive(Debug, Clone)]
struct DedupEntry {
    seen_at: Instant,
    fingerprint: DedupFingerprint,
}

#[derive(Debug, Clone)]
struct NotifyChannelGate {
    notify_bucket: TokenBucket,
    dismiss_bucket: TokenBucket,
    recent: HashMap<(String, String), DedupEntry>,
}

impl NotifyChannelGate {
    fn new(now: Instant) -> Self {
        Self {
            notify_bucket: TokenBucket::new(NOTIFY_BURST_CAP, NOTIFY_REFILL_PER_SEC, now),
            dismiss_bucket: TokenBucket::new(DISMISS_BURST_CAP, DISMISS_REFILL_PER_SEC, now),
            recent: HashMap::new(),
        }
    }

    fn check_notification(
        &mut self,
        notif: &DeviceNotification,
        now: Instant,
    ) -> NotifyGateDecision {
        let key = (notif.app_id.clone(), notif.notification_id.clone());
        let fp = DedupFingerprint::from_notification(notif);
        if let Some(prev) = self.recent.get(&key)
            && now.saturating_duration_since(prev.seen_at) < NOTIFY_DEDUP_WINDOW
            && prev.fingerprint == fp
        {
            return NotifyGateDecision::Duplicate;
        }
        if !self.notify_bucket.try_consume(now) {
            return NotifyGateDecision::RateLimited;
        }
        if self.recent.len() >= MAX_NOTIFY_DEDUP_ENTRIES && !self.recent.contains_key(&key) {
            self.recent
                .retain(|_, v| now.saturating_duration_since(v.seen_at) < NOTIFY_DEDUP_WINDOW);
            if self.recent.len() >= MAX_NOTIFY_DEDUP_ENTRIES
                && let Some(oldest_key) = self
                    .recent
                    .iter()
                    .min_by_key(|(_, v)| v.seen_at)
                    .map(|(k, _)| k.clone())
            {
                self.recent.remove(&oldest_key);
            }
        }
        self.recent.insert(
            key,
            DedupEntry {
                seen_at: now,
                fingerprint: fp,
            },
        );
        NotifyGateDecision::Allow
    }

    fn check_dismiss(
        &mut self,
        dismiss: &DeviceNotificationDismiss,
        now: Instant,
    ) -> NotifyGateDecision {
        // Clear matching dedup entries so a legitimate re-post immediately after dismiss is allowed.
        self.recent.retain(|(app_id, notif_id), _| {
            let matches_id = dismiss
                .notification_id
                .as_deref()
                .is_some_and(|id| id == notif_id);
            let matches_app = dismiss.app_id.as_deref().is_some_and(|app| app == app_id);
            match (&dismiss.notification_id, &dismiss.app_id) {
                (Some(_), Some(_)) => !(matches_id && matches_app),
                (Some(_), None) => !matches_id,
                (None, Some(_)) => !matches_app,
                (None, None) => true,
            }
        });
        if !self.dismiss_bucket.try_consume(now) {
            return NotifyGateDecision::RateLimited;
        }
        NotifyGateDecision::Allow
    }
}

/// Per-peer bidirectional notification rate limiter and short-window dedup guard.
///
/// Lives directly inside `ConnectedPeer` (in-memory only; automatically dropped on disconnect).
#[derive(Debug, Clone)]
pub(super) struct PeerNotifyGate {
    inbound: NotifyChannelGate,
    outbound: NotifyChannelGate,
}

impl PeerNotifyGate {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            inbound: NotifyChannelGate::new(now),
            outbound: NotifyChannelGate::new(now),
        }
    }

    pub(super) fn check_inbound_notification(
        &mut self,
        notif: &DeviceNotification,
        now: Instant,
    ) -> NotifyGateDecision {
        self.inbound.check_notification(notif, now)
    }

    pub(super) fn check_inbound_dismiss(
        &mut self,
        dismiss: &DeviceNotificationDismiss,
        now: Instant,
    ) -> NotifyGateDecision {
        self.inbound.check_dismiss(dismiss, now)
    }

    pub(super) fn check_outbound_notification(
        &mut self,
        notif: &DeviceNotification,
        now: Instant,
    ) -> NotifyGateDecision {
        self.outbound.check_notification(notif, now)
    }

    pub(super) fn check_outbound_dismiss(
        &mut self,
        dismiss: &DeviceNotificationDismiss,
        now: Instant,
    ) -> NotifyGateDecision {
        self.outbound.check_dismiss(dismiss, now)
    }
}

impl DeskHubRuntime {
    /// Returns `true` iff both the local device and `peer_id` operate in `Personal` relation
    /// over a live non-table-only session.
    pub(super) fn peer_allows_device_notifications(&self, peer_id: &DeviceId) -> bool {
        if self.config.device_mode != DeviceMode::Personal {
            return false;
        }
        let Some(peer) = self.peers.get(peer_id) else {
            return false;
        };
        if peer.session.is_closed() || peer.session.table_only() {
            return false;
        }
        self.effective_peer_policy(peer_id).relation == PeerRelation::Personal
    }

    /// Validates, rate-limits, and forwards a metadata-only [`DeviceNotification`] over Lane-2
    /// best-effort control sending to eligible `Personal` peers advertising
    /// [`DEVICE_NOTIFY_CAP_PROBE`].
    pub(super) fn publish_device_notification(
        &mut self,
        mut notification: DeviceNotification,
        target: Option<DeviceId>,
    ) -> Result<Vec<DeviceId>, String> {
        notification
            .validate()
            .map_err(|e| format!("invalid_notification: {e}"))?;
        if notification.timestamp_ms == 0 {
            notification.timestamp_ms = now_epoch_ms();
        }
        if self.config.device_mode != DeviceMode::Personal {
            return Err(format!(
                "{}: cross-device notifications are disabled in shared device mode",
                DenialReason::UserDenied.as_code()
            ));
        }
        let now = Instant::now();

        if let Some(target_id) = target {
            if !self.peers.contains_key(&target_id) {
                return Err(format!(
                    "{}: peer `{target_id}` is not connected",
                    DenialReason::DeviceOffline.as_code()
                ));
            }
            if !self.peer_allows_device_notifications(&target_id) {
                return Err(format!(
                    "{}: cross-device notifications are restricted to Personal peers",
                    DenialReason::UserDenied.as_code()
                ));
            }
            let Some(peer) = self.peers.get_mut(&target_id) else {
                return Err(format!(
                    "{}: peer `{target_id}` is not connected",
                    DenialReason::DeviceOffline.as_code()
                ));
            };
            if !peer.supports_device_notify {
                return Err(format!(
                    "{}: peer `{target_id}` does not support device notifications",
                    DenialReason::PlatformUnsupported.as_code()
                ));
            }
            match peer
                .notify_gate
                .check_outbound_notification(&notification, now)
            {
                NotifyGateDecision::Allow => {}
                NotifyGateDecision::Duplicate => return Ok(Vec::new()),
                NotifyGateDecision::RateLimited => {
                    return Err(
                        "rate_limited: notification rate limit exceeded for peer".to_owned()
                    );
                }
            }
            let msg = ControlMessage::DeviceNotification(Box::new(notification));
            if peer.control.try_send_low_priority(msg) {
                return Ok(vec![target_id]);
            }
            return Err("backpressure: peer control lane busy".to_owned());
        }

        let eligible_ids: Vec<DeviceId> = self
            .peers
            .iter()
            .filter(|(id, peer)| {
                peer.supports_device_notify && self.peer_allows_device_notifications(id)
            })
            .map(|(id, _)| id.clone())
            .collect();

        let mut sent = Vec::with_capacity(eligible_ids.len());
        for peer_id in eligible_ids {
            let Some(peer) = self.peers.get_mut(&peer_id) else {
                continue;
            };
            if peer
                .notify_gate
                .check_outbound_notification(&notification, now)
                != NotifyGateDecision::Allow
            {
                continue;
            }
            let msg = ControlMessage::DeviceNotification(Box::new(notification.clone()));
            if peer.control.try_send_low_priority(msg) {
                sent.push(peer_id);
            }
        }
        Ok(sent)
    }

    /// Validates, rate-limits, and forwards a [`DeviceNotificationDismiss`] over Lane-2
    /// best-effort control sending to eligible `Personal` peers advertising
    /// [`DEVICE_NOTIFY_CAP_PROBE`].
    pub(super) fn dismiss_device_notification(
        &mut self,
        mut dismiss: DeviceNotificationDismiss,
        target: Option<DeviceId>,
    ) -> Result<Vec<DeviceId>, String> {
        dismiss
            .validate()
            .map_err(|e| format!("invalid_notification_dismiss: {e}"))?;
        if dismiss.timestamp_ms == 0 {
            dismiss.timestamp_ms = now_epoch_ms();
        }
        if self.config.device_mode != DeviceMode::Personal {
            return Err(format!(
                "{}: cross-device notifications are disabled in shared device mode",
                DenialReason::UserDenied.as_code()
            ));
        }
        let now = Instant::now();

        if let Some(target_id) = target {
            if !self.peers.contains_key(&target_id) {
                return Err(format!(
                    "{}: peer `{target_id}` is not connected",
                    DenialReason::DeviceOffline.as_code()
                ));
            }
            if !self.peer_allows_device_notifications(&target_id) {
                return Err(format!(
                    "{}: cross-device notifications are restricted to Personal peers",
                    DenialReason::UserDenied.as_code()
                ));
            }
            let Some(peer) = self.peers.get_mut(&target_id) else {
                return Err(format!(
                    "{}: peer `{target_id}` is not connected",
                    DenialReason::DeviceOffline.as_code()
                ));
            };
            if !peer.supports_device_notify {
                return Err(format!(
                    "{}: peer `{target_id}` does not support device notifications",
                    DenialReason::PlatformUnsupported.as_code()
                ));
            }
            match peer.notify_gate.check_outbound_dismiss(&dismiss, now) {
                NotifyGateDecision::Allow => {}
                NotifyGateDecision::Duplicate => return Ok(Vec::new()),
                NotifyGateDecision::RateLimited => {
                    return Err("rate_limited: dismiss rate limit exceeded for peer".to_owned());
                }
            }
            let msg = ControlMessage::DeviceNotificationDismiss(Box::new(dismiss));
            if peer.control.try_send_low_priority(msg) {
                return Ok(vec![target_id]);
            }
            return Err("backpressure: peer control lane busy".to_owned());
        }

        let eligible_ids: Vec<DeviceId> = self
            .peers
            .iter()
            .filter(|(id, peer)| {
                peer.supports_device_notify && self.peer_allows_device_notifications(id)
            })
            .map(|(id, _)| id.clone())
            .collect();

        let mut sent = Vec::with_capacity(eligible_ids.len());
        for peer_id in eligible_ids {
            let Some(peer) = self.peers.get_mut(&peer_id) else {
                continue;
            };
            if peer.notify_gate.check_outbound_dismiss(&dismiss, now) != NotifyGateDecision::Allow {
                continue;
            }
            let msg = ControlMessage::DeviceNotificationDismiss(Box::new(dismiss.clone()));
            if peer.control.try_send_low_priority(msg) {
                sent.push(peer_id);
            }
        }
        Ok(sent)
    }

    /// Handles an inbound [`ControlMessage::DeviceNotification`]: strictly enforces
    /// `PeerRelation::Personal`, payload validation, and per-peer inbound dedup/rate-limiting.
    /// Never persists or logs raw notification text.
    pub(super) fn handle_incoming_device_notification(
        &mut self,
        peer_id: &DeviceId,
        notification: DeviceNotification,
    ) {
        if !self.peer_allows_device_notifications(peer_id) {
            return;
        }
        if notification.validate().is_err() {
            return;
        }
        let now = Instant::now();
        let allowed = self.peers.get_mut(peer_id).is_some_and(|peer| {
            peer.notify_gate
                .check_inbound_notification(&notification, now)
                == NotifyGateDecision::Allow
        });
        if !allowed {
            return;
        }
        let _ = self
            .notify_tx
            .send(HubNotification::PeerNotificationReceived {
                from: peer_id.clone(),
                notification,
            });
    }

    /// Handles an inbound [`ControlMessage::DeviceNotificationDismiss`]: strictly enforces
    /// `PeerRelation::Personal`, payload validation, and per-peer inbound rate-limiting.
    pub(super) fn handle_incoming_device_notification_dismiss(
        &mut self,
        peer_id: &DeviceId,
        dismiss: DeviceNotificationDismiss,
    ) {
        if !self.peer_allows_device_notifications(peer_id) {
            return;
        }
        if dismiss.validate().is_err() {
            return;
        }
        let now = Instant::now();
        let allowed = self.peers.get_mut(peer_id).is_some_and(|peer| {
            peer.notify_gate.check_inbound_dismiss(&dismiss, now) == NotifyGateDecision::Allow
        });
        if !allowed {
            return;
        }
        let _ = self
            .notify_tx
            .send(HubNotification::PeerNotificationDismissed {
                from: peer_id.clone(),
                dismiss,
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_notif(
        id: &str,
        app: &str,
        count: Option<u32>,
        summary: Option<&str>,
    ) -> DeviceNotification {
        DeviceNotification {
            notification_id: id.to_owned(),
            app_id: app.to_owned(),
            app_name: "WeChat".to_owned(),
            unread_count: count,
            summary: summary.map(str::to_owned),
            kind: NotificationKind::AppBadge,
            timestamp_ms: 1_765_000_000_000,
        }
    }

    #[test]
    fn dedup_suppresses_identical_within_window_but_allows_updates_and_after_dismiss() {
        let t0 = Instant::now();
        let mut gate = PeerNotifyGate::new(t0);
        let n1 = sample_notif("n-1", "com.tencent.xin", Some(1), Some("1 条新消息"));

        assert_eq!(
            gate.check_inbound_notification(&n1, t0),
            NotifyGateDecision::Allow
        );
        // Exact duplicate within 2s is suppressed.
        assert_eq!(
            gate.check_inbound_notification(&n1, t0 + Duration::from_millis(500)),
            NotifyGateDecision::Duplicate
        );
        // Updated unread count passes immediately so HUD coalesces count in place.
        let n2 = sample_notif("n-1", "com.tencent.xin", Some(2), Some("2 条新消息"));
        assert_eq!(
            gate.check_inbound_notification(&n2, t0 + Duration::from_millis(600)),
            NotifyGateDecision::Allow
        );
        // Dismiss clears dedup entry so re-posting n2 right away is allowed.
        let dismiss = DeviceNotificationDismiss::by_app("com.tencent.xin", 10);
        assert_eq!(
            gate.check_inbound_dismiss(&dismiss, t0 + Duration::from_millis(700)),
            NotifyGateDecision::Allow
        );
        assert_eq!(
            gate.check_inbound_notification(&n2, t0 + Duration::from_millis(800)),
            NotifyGateDecision::Allow
        );
        // After dedup window expires, identical notification is allowed again.
        assert_eq!(
            gate.check_inbound_notification(&n2, t0 + Duration::from_secs(3)),
            NotifyGateDecision::Allow
        );
    }

    #[test]
    fn rate_limiter_caps_burst_refills_and_bounds_dedup_memory() {
        let t0 = Instant::now();
        let mut gate = PeerNotifyGate::new(t0);

        // Exhaust burst capacity (16) with distinct notification IDs.
        for i in 0..16 {
            let n = sample_notif(&format!("id-{i}"), "com.example.chat", Some(i + 1), None);
            assert_eq!(
                gate.check_inbound_notification(&n, t0),
                NotifyGateDecision::Allow,
                "burst item {i} should pass"
            );
        }
        // 17th distinct notification at same instant is rate-limited.
        let flood = sample_notif("id-16", "com.example.chat", Some(17), None);
        assert_eq!(
            gate.check_inbound_notification(&flood, t0),
            NotifyGateDecision::RateLimited
        );
        // Outbound channel is independent and still has full burst budget.
        assert_eq!(
            gate.check_outbound_notification(&flood, t0),
            NotifyGateDecision::Allow
        );
        // After 250ms (1 token at 4/sec), one more inbound notification is permitted.
        assert_eq!(
            gate.check_inbound_notification(&flood, t0 + Duration::from_millis(260)),
            NotifyGateDecision::Allow
        );

        // Verify dedup cache stays strictly bounded to MAX_NOTIFY_DEDUP_ENTRIES even over many IDs.
        let mut t = t0 + Duration::from_secs(10);
        for i in 0..(MAX_NOTIFY_DEDUP_ENTRIES * 2) {
            let n = sample_notif(&format!("many-{i}"), "com.example.chat", Some(1), None);
            let _ = gate.check_inbound_notification(&n, t);
            t += Duration::from_millis(300);
        }
        assert!(
            gate.inbound.recent.len() <= MAX_NOTIFY_DEDUP_ENTRIES,
            "dedup map exceeded bound: {}",
            gate.inbound.recent.len()
        );
    }
}
