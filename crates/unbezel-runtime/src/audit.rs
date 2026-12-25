//! Which CLI and MCP callers the user has allowed, and the log of what was done on this device
//! or from it.
//!
//! Callers name themselves, and any program running as the user can read the control token. The
//! approval keeps a client from acting before the user has heard of it, and keeps a revoked one
//! from coming back under a new name. It is no sandbox against a program that lies about its name.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    thread::JoinHandle,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use unbezel_proto::{ActivityRecord, CallerIdentity, CallerKind, DenialReason};
use unbezel_transport::storage::{data_dir, rename, write_atomic};

use crate::log_store::UnbezelLogStore;

const MAX_ACTIVITY_RECORDS: usize = 500;
/// Quickly repeated steps of one caller, such as the frames of a live view, share one record.
const REPEAT_WINDOW_MS: u64 = 60_000;
/// How far back to look for the record a repeated step belongs to.
const REPEAT_LOOKBACK: usize = 16;
/// Names arrive from other programs and devices and end up in the UI.
const MAX_CALLER_TEXT_CHARS: usize = 64;

/// Where the desktop app keeps its activity log.
pub fn default_activity_path() -> PathBuf {
    data_dir().join("activity.json")
}

/// A CLI or MCP client that has called this device. Neither `approved` nor `revoked` means the
/// user has not decided yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerRecord {
    pub caller_id: String,
    pub kind: CallerKind,
    pub label: Option<String>,
    #[serde(default)]
    pub approved: bool,
    /// It tried something that needs the user's approval and is still waiting for it.
    #[serde(default)]
    pub awaiting_approval: bool,
    pub revoked: bool,
    pub first_seen_ms: u64,
    pub last_seen_ms: u64,
    pub request_count: u64,
}

/// Thread-safe registry tracking callers and recording privacy-safe activity audit entries.
#[derive(Debug)]
pub struct AuditAndCallerState {
    callers: RwLock<HashMap<String, CallerRecord>>,
    records: Arc<RwLock<VecDeque<ActivityRecord>>>,
    next_record_id: AtomicU64,
    approval_requested: Notify,
    saver: Option<Saver>,
}

/// Saves the activity log on its own thread so callers never wait for the disk.
#[derive(Debug)]
struct Saver {
    tx: Option<SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Saver {
    fn spawn(path: PathBuf, records: Arc<RwLock<VecDeque<ActivityRecord>>>) -> Option<Self> {
        // One slot is enough: whichever save runs next writes everything recorded until then.
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let thread = std::thread::Builder::new()
            .name("unbezel-activity".to_owned())
            .spawn(move || {
                for () in rx {
                    let body = records
                        .read()
                        .ok()
                        .and_then(|records| serde_json::to_vec(&*records).ok());
                    if let Some(body) = body {
                        let _ = write_atomic(&path, &body);
                    }
                }
            })
            .ok()?;
        Some(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    fn request(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(());
        }
    }
}

impl Drop for Saver {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Reads a saved log. One that cannot be read is set aside instead of being overwritten.
fn load_records(path: &Path) -> VecDeque<ActivityRecord> {
    let Ok(raw) = std::fs::read(path) else {
        return VecDeque::new();
    };
    let Ok(mut records) = serde_json::from_slice::<VecDeque<ActivityRecord>>(&raw) else {
        let _ = rename(path, &path.with_extension("json.bad"));
        return VecDeque::new();
    };
    records.truncate(MAX_ACTIVITY_RECORDS);
    records
}

impl Default for AuditAndCallerState {
    fn default() -> Self {
        Self::new()
    }
}

impl AuditAndCallerState {
    /// Keeps the activity log in memory only.
    pub fn new() -> Self {
        Self::with_records(VecDeque::new(), None)
    }

    /// Continues the activity log saved at `path`.
    pub fn with_file(path: PathBuf) -> Self {
        Self::with_records(load_records(&path), Some(path))
    }

    fn with_records(records: VecDeque<ActivityRecord>, path: Option<PathBuf>) -> Self {
        let next_id = records.iter().map(|r| r.id).max().map_or(1, |id| id + 1);
        let records = Arc::new(RwLock::new(records));
        let saver = path.and_then(|path| Saver::spawn(path, Arc::clone(&records)));
        Self {
            callers: RwLock::new(HashMap::new()),
            records,
            next_record_id: AtomicU64::new(next_id),
            approval_requested: Notify::new(),
            saver,
        }
    }

    /// Restores the user's earlier decisions. A caller on both lists stays revoked.
    pub fn load_callers(&self, approved: &[String], revoked: &[String]) {
        for id in approved.iter().filter(|id| !id.trim().is_empty()) {
            self.approve_caller(id);
        }
        for id in revoked.iter().filter(|id| !id.trim().is_empty()) {
            self.revoke_caller(id);
        }
    }

    /// Resolves once a caller the user has not decided on tries something that needs approval.
    pub async fn approval_requested(&self) {
        self.approval_requested.notified().await;
    }

    /// Notes the call and checks whether `caller` may make it. A revoked caller may do nothing.
    /// With `needs_approval`, one the user has not allowed yet is turned away as well.
    pub fn check_and_touch(
        &self,
        caller: &CallerIdentity,
        needs_approval: bool,
    ) -> Result<(), (DenialReason, String)> {
        let now = now_unix_ms();
        let mut guard = self.callers.write().expect("callers lock");
        let entry = guard
            .entry(caller.caller_id.clone())
            .or_insert_with(|| CallerRecord::new(&caller.caller_id, caller.kind, now));
        // The saved decisions only hold the ID, so the first call fills in the rest.
        if entry.request_count == 0 {
            entry.kind = caller.kind;
        }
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
        if needs_approval && !entry.approved {
            if !std::mem::replace(&mut entry.awaiting_approval, true) {
                self.approval_requested.notify_one();
            }
            return Err((
                DenialReason::ApprovalRequired,
                format!(
                    "`{}` has not been allowed to act yet; ask the user to click 允许 in the \
                     Unbezel desktop app (设置 → 远程访问), then retry",
                    caller.caller_id
                ),
            ));
        }
        Ok(())
    }

    /// Revokes `caller_id` so subsequent calls fail with [`DenialReason::CallerRevoked`]
    /// without affecting other callers.
    pub fn revoke_caller(&self, caller_id: &str) {
        self.decide(caller_id, false);
    }

    /// Allows `caller_id` to act, whether it is new or was revoked. Only for decisions the user
    /// makes in the app.
    pub fn approve_caller(&self, caller_id: &str) {
        self.decide(caller_id, true);
    }

    fn decide(&self, caller_id: &str, approved: bool) {
        if let Ok(mut guard) = self.callers.write() {
            let entry = guard.entry(caller_id.to_owned()).or_insert_with(|| {
                CallerRecord::new(caller_id, CallerKind::McpClient, now_unix_ms())
            });
            entry.approved = approved;
            entry.revoked = !approved;
            entry.awaiting_approval = false;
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

    pub fn approved_caller_ids(&self) -> Vec<String> {
        self.caller_ids(|r| r.approved)
    }

    pub fn revoked_caller_ids(&self) -> Vec<String> {
        self.caller_ids(|r| r.revoked)
    }

    fn caller_ids(&self, matches: impl Fn(&CallerRecord) -> bool) -> Vec<String> {
        let mut ids: Vec<String> = self.callers.read().map_or_default(|g| {
            g.values()
                .filter(|r| matches(r))
                .map(|r| r.caller_id.clone())
                .collect()
        });
        ids.sort();
        ids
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
        self.push(ActivityRecord {
            id: 0,
            timestamp_ms: now_unix_ms(),
            caller_id: caller.caller_id.clone(),
            caller_kind: caller.kind,
            source_device: None,
            target_device: target_device.into(),
            operation: operation.into(),
            execution_account,
            transport: transport.into(),
            ok,
            denial_reason,
            summary: summary.into(),
            count: 1,
        });
    }

    /// Adds a record, or counts it towards the one it repeats. Returns whether it is a new one.
    fn push(&self, mut rec: ActivityRecord) -> bool {
        let Ok(mut guard) = self.records.write() else {
            return false;
        };
        let repeated = is_repeatable(&rec.operation)
            .then(|| {
                guard
                    .iter()
                    .take(REPEAT_LOOKBACK)
                    .position(|old| repeats(old, &rec))
            })
            .flatten()
            .and_then(|at| guard.remove(at));
        let is_new = repeated.is_none();
        if let Some(old) = repeated {
            rec.id = old.id;
            rec.count = old.count.saturating_add(1);
        } else {
            rec.id = self.next_record_id.fetch_add(1, Ordering::Relaxed);
            guard.truncate(MAX_ACTIVITY_RECORDS - 1);
        }
        guard.push_front(rec);
        drop(guard);
        // Repeats only move a counter, which the next save picks up.
        if is_new && let Some(saver) = &self.saver {
            saver.request();
        }
        is_new
    }

    pub fn recent_activity(&self, limit: usize) -> Vec<ActivityRecord> {
        self.records
            .read()
            .map_or_default(|g| g.iter().take(limit.max(1)).cloned().collect())
    }
}

impl CallerRecord {
    fn new(caller_id: &str, kind: CallerKind, now: u64) -> Self {
        Self {
            caller_id: caller_id.to_owned(),
            kind,
            label: None,
            approved: false,
            awaiting_approval: false,
            revoked: false,
            first_seen_ms: now,
            last_seen_ms: now,
            request_count: 0,
        }
    }
}

fn is_repeatable(operation: &str) -> bool {
    matches!(
        operation,
        "screenshot" | "pointer" | "keyboard" | "clipboard_read" | "clipboard_write"
    )
}

fn repeats(old: &ActivityRecord, new: &ActivityRecord) -> bool {
    new.timestamp_ms.saturating_sub(old.timestamp_ms) <= REPEAT_WINDOW_MS
        && old.caller_id == new.caller_id
        && old.source_device == new.source_device
        && old.target_device == new.target_device
        && old.operation == new.operation
        && old.ok == new.ok
        && old.denial_reason == new.denial_reason
}

/// Who made a request, as told by a program or device we cannot check. Trims what will be shown.
pub(crate) fn clean_identity(caller: &CallerIdentity) -> CallerIdentity {
    let clean = |text: &str| -> String {
        text.trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_CALLER_TEXT_CHARS)
            .collect()
    };
    let caller_id = clean(&caller.caller_id);
    CallerIdentity {
        caller_id: if caller_id.is_empty() {
            "unknown".to_owned()
        } else {
            caller_id
        },
        kind: caller.kind,
        label: caller.label.as_deref().map(clean),
    }
}

/// A request from another device that this one is carrying out. Finishing it writes the record.
#[derive(Debug)]
pub struct ServedRequest {
    pub(crate) audit: Arc<AuditAndCallerState>,
    pub(crate) log: Arc<UnbezelLogStore>,
    pub(crate) caller: CallerIdentity,
    pub(crate) source_device: String,
    pub(crate) target_device: String,
    pub(crate) operation: &'static str,
}

impl ServedRequest {
    /// A failure carries its reason if there is a known one.
    /// `summary` must not carry commands, paths, or content.
    pub(crate) fn finish(
        self,
        outcome: Result<(), Option<DenialReason>>,
        execution_account: Option<String>,
        summary: impl Into<String>,
    ) {
        let ok = outcome.is_ok();
        let line = format!(
            "`{}` on `{}`: {} {}",
            self.caller.caller_id,
            self.source_device,
            self.operation,
            if ok { "ok" } else { "denied or failed" },
        );
        let is_new = self.audit.push(ActivityRecord {
            id: 0,
            timestamp_ms: now_unix_ms(),
            caller_id: self.caller.caller_id,
            caller_kind: self.caller.kind,
            source_device: Some(self.source_device),
            target_device: self.target_device,
            operation: self.operation.to_owned(),
            execution_account,
            transport: "quic".to_owned(),
            ok,
            denial_reason: outcome.err().flatten(),
            summary: summary.into(),
            count: 1,
        });
        if is_new {
            self.log
                .record(if ok { "info" } else { "warn" }, "remote", line);
        }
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

        state.load_callers(&["mcp:claude".into(), "mcp:codex".into()], &[]);
        assert!(state.check_and_touch(&mcp_a, true).is_ok());
        assert!(state.check_and_touch(&mcp_b, true).is_ok());

        state.revoke_caller("mcp:claude");
        let err = state.check_and_touch(&mcp_a, false).unwrap_err();
        assert_eq!(err.0, DenialReason::CallerRevoked);
        assert!(state.check_and_touch(&mcp_b, true).is_ok());

        state.approve_caller("mcp:claude");
        assert!(state.check_and_touch(&mcp_a, true).is_ok());
    }

    fn mcp(id: &str) -> CallerIdentity {
        CallerIdentity {
            caller_id: id.to_owned(),
            kind: CallerKind::McpClient,
            label: None,
        }
    }

    #[test]
    fn a_revoked_caller_gains_nothing_from_a_new_name() {
        let state = AuditAndCallerState::new();
        state.load_callers(&["mcp:claude".into()], &["mcp:claude".into()]);
        assert!(state.check_and_touch(&mcp("mcp:claude"), false).is_err());

        let renamed = mcp("mcp:claude-2");
        assert!(state.check_and_touch(&renamed, false).is_ok());
        assert!(!state.list_callers().iter().any(|c| c.awaiting_approval));
        let (reason, message) = state.check_and_touch(&renamed, true).unwrap_err();
        assert_eq!(reason, DenialReason::ApprovalRequired);
        assert!(message.contains("mcp:claude-2"));
        assert!(
            state
                .list_callers()
                .iter()
                .any(|c| c.caller_id == "mcp:claude-2" && c.awaiting_approval)
        );
        assert!(state.approved_caller_ids().is_empty());
        assert_eq!(state.revoked_caller_ids(), ["mcp:claude"]);
    }

    fn record(state: &AuditAndCallerState, operation: &str) {
        state.record_activity(&mcp("mcp:a"), "pc", operation, None, "quic", true, None, "ok");
    }

    #[test]
    fn repeated_steps_share_a_record_but_commands_never_do() {
        let state = AuditAndCallerState::new();
        for _ in 0..30 {
            record(&state, "screenshot");
            record(&state, "pointer");
        }
        record(&state, "exec_command");
        record(&state, "exec_command");
        let seen: Vec<_> = state
            .recent_activity(100)
            .into_iter()
            .map(|r| (r.operation, r.count))
            .collect();
        let expected = [
            ("exec_command", 1),
            ("exec_command", 1),
            ("pointer", 30),
            ("screenshot", 30),
        ]
        .map(|(operation, count)| (operation.to_owned(), count));
        assert_eq!(seen, expected);
    }

    #[test]
    fn the_activity_log_survives_a_restart_and_a_damaged_file_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.json");
        let first = AuditAndCallerState::with_file(path.clone());
        for _ in 0..MAX_ACTIVITY_RECORDS + 5 {
            record(&first, "exec_command");
        }
        let before = first.recent_activity(MAX_ACTIVITY_RECORDS);
        drop(first);

        let second = AuditAndCallerState::with_file(path.clone());
        assert_eq!(second.recent_activity(MAX_ACTIVITY_RECORDS), before);
        record(&second, "exec_command");
        assert_eq!(second.recent_activity(1)[0].id, before[0].id + 1);
        drop(second);

        std::fs::write(&path, b"{").unwrap();
        assert!(AuditAndCallerState::with_file(path.clone()).recent_activity(1).is_empty());
        assert_eq!(std::fs::read(path.with_extension("json.bad")).unwrap(), b"{");
    }

    #[test]
    fn names_from_elsewhere_are_trimmed_before_they_are_shown() {
        let cleaned = clean_identity(&mcp(&format!("  a\n{}", "b".repeat(500))));
        assert_eq!(cleaned.caller_id.chars().count(), MAX_CALLER_TEXT_CHARS);
        assert!(!cleaned.caller_id.contains('\n'));
        assert_eq!(clean_identity(&mcp(" \t")).caller_id, "unknown");
    }
}
