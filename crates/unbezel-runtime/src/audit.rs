//! P0 caller identity registry (revocation isolation across human UI, CLI, and MCP clients)
//! and P1 privacy-safe activity audit log.

use std::{
    collections::{HashMap, VecDeque},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use unbezel_core::{LockRank, OrderedRwLock};
use unbezel_proto::{ActivityRecord, CallerIdentity, CallerKind, DenialReason};

const MAX_ACTIVITY_RECORDS: usize = 500;

/// Tracked caller record supporting independent per-client authorization and revocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerRecord {
    pub caller_id: String,
    pub kind: CallerKind,
    pub label: Option<String>,
    pub revoked: bool,
    pub first_seen_ms: u64,
    pub last_seen_ms: u64,
    pub request_count: u64,
}

/// Thread-safe registry tracking callers and recording privacy-safe activity audit entries.
#[derive(Debug)]
pub struct AuditAndCallerState {
    callers: OrderedRwLock<HashMap<String, CallerRecord>>,
    records: OrderedRwLock<VecDeque<ActivityRecord>>,
    next_record_id: AtomicU64,
}

impl Default for AuditAndCallerState {
    fn default() -> Self {
        Self::new()
    }
}

impl AuditAndCallerState {
    pub fn new() -> Self {
        Self {
            callers: OrderedRwLock::new(
                HashMap::new(),
                LockRank::AUDIT_CALLERS,
                "AuditAndCallerState::callers",
            ),
            records: OrderedRwLock::new(
                VecDeque::with_capacity(MAX_ACTIVITY_RECORDS),
                LockRank::AUDIT_RECORDS,
                "AuditAndCallerState::records",
            ),
            next_record_id: AtomicU64::new(1),
        }
    }

    /// Pre-loads previously revoked caller IDs from persistent app config.
    pub fn load_revoked_callers<I>(&self, ids: I)
    where
        I: IntoIterator<Item = String>,
    {
        let now = now_unix_ms();
        if let Ok(mut guard) = self.callers.write() {
            for caller_id in ids {
                if caller_id.trim().is_empty() {
                    continue;
                }
                guard
                    .entry(caller_id.clone())
                    .and_modify(|r| r.revoked = true)
                    .or_insert_with(|| CallerRecord {
                        caller_id,
                        kind: CallerKind::McpClient,
                        label: None,
                        revoked: true,
                        first_seen_ms: now,
                        last_seen_ms: now,
                        request_count: 0,
                    });
            }
        }
    }

    /// Checks whether `caller` is permitted and updates its last-seen metadata.
    pub fn check_and_touch(&self, caller: &CallerIdentity) -> Result<(), (DenialReason, String)> {
        let now = now_unix_ms();
        let mut guard = self.callers.write().expect("callers lock");
        let entry = guard
            .entry(caller.caller_id.clone())
            .or_insert_with(|| CallerRecord {
                caller_id: caller.caller_id.clone(),
                kind: caller.kind,
                label: caller.label.clone(),
                revoked: false,
                first_seen_ms: now,
                last_seen_ms: now,
                request_count: 0,
            });
        entry.last_seen_ms = now;
        entry.request_count = entry.request_count.saturating_add(1);
        if entry.label.is_none() && caller.label.is_some() {
            entry.label.clone_from(&caller.label);
        }
        if entry.revoked {
            return Err((
                DenialReason::CallerRevoked,
                format!(
                    "caller `{}` ({:?}) has been revoked by the local user",
                    caller.caller_id, caller.kind
                ),
            ));
        }
        Ok(())
    }

    /// Revokes `caller_id` so subsequent calls fail with [`DenialReason::CallerRevoked`]
    /// without affecting other callers.
    pub fn revoke_caller(&self, caller_id: &str) {
        let now = now_unix_ms();
        if let Ok(mut guard) = self.callers.write() {
            guard
                .entry(caller_id.to_owned())
                .and_modify(|r| r.revoked = true)
                .or_insert_with(|| CallerRecord {
                    caller_id: caller_id.to_owned(),
                    kind: CallerKind::McpClient,
                    label: None,
                    revoked: true,
                    first_seen_ms: now,
                    last_seen_ms: now,
                    request_count: 0,
                });
        }
    }

    /// Restores authorization for a previously revoked `caller_id`.
    pub fn restore_caller(&self, caller_id: &str) {
        if let Ok(mut guard) = self.callers.write()
            && let Some(rec) = guard.get_mut(caller_id)
        {
            rec.revoked = false;
        }
    }

    pub fn list_callers(&self) -> Vec<CallerRecord> {
        let mut out: Vec<CallerRecord> = self
            .callers
            .read()
            .map_or_default(|g| g.values().cloned().collect());
        out.sort_by_key(|a| std::cmp::Reverse(a.last_seen_ms));
        out
    }

    pub fn revoked_caller_ids(&self) -> Vec<String> {
        self.callers.read().map_or_default(|g| {
            g.values()
                .filter(|r| r.revoked)
                .map(|r| r.caller_id.clone())
                .collect()
        })
    }

    /// Records a privacy-safe audit entry (never stores command bodies, credentials, screenshots,
    /// or clipboard contents).
    #[allow(clippy::too_many_arguments)]
    pub fn record_activity(
        &self,
        caller: &CallerIdentity,
        target_device: impl Into<String>,
        operation: impl Into<String>,
        execution_account: Option<String>,
        transport: impl Into<String>,
        ok: bool,
        denial_reason: Option<DenialReason>,
        summary: impl Into<String>,
    ) {
        let id = self.next_record_id.fetch_add(1, Ordering::Relaxed);
        let rec = ActivityRecord {
            id,
            timestamp_ms: now_unix_ms(),
            caller_id: caller.caller_id.clone(),
            caller_kind: caller.kind,
            target_device: target_device.into(),
            operation: operation.into(),
            execution_account,
            transport: transport.into(),
            ok,
            denial_reason,
            summary: summary.into(),
        };
        if let Ok(mut guard) = self.records.write() {
            if guard.len() >= MAX_ACTIVITY_RECORDS {
                guard.pop_back();
            }
            guard.push_front(rec);
        }
    }

    pub fn recent_activity(&self, limit: usize) -> Vec<ActivityRecord> {
        self.records
            .read()
            .map_or_default(|g| g.iter().take(limit.max(1)).cloned().collect())
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoking_one_caller_isolates_other_callers() {
        let state = AuditAndCallerState::new();
        let mcp_a = CallerIdentity {
            caller_id: "mcp:claude".to_owned(),
            kind: CallerKind::McpClient,
            label: Some("Claude".to_owned()),
        };
        let mcp_b = CallerIdentity {
            caller_id: "mcp:codex".to_owned(),
            kind: CallerKind::McpClient,
            label: Some("Codex".to_owned()),
        };

        assert!(state.check_and_touch(&mcp_a).is_ok());
        assert!(state.check_and_touch(&mcp_b).is_ok());

        state.revoke_caller("mcp:claude");
        let err = state.check_and_touch(&mcp_a).unwrap_err();
        assert_eq!(err.0, DenialReason::CallerRevoked);
        assert!(state.check_and_touch(&mcp_b).is_ok());

        state.restore_caller("mcp:claude");
        assert!(state.check_and_touch(&mcp_a).is_ok());
    }
}
