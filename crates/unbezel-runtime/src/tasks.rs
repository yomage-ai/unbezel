//! The executing desktop owns the job. A reconnect only replaces the authenticated
//! transport, never the process, owner, output cursor, or deadline.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use tokio::sync::watch;
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_proto::{
    CommandOutcome, RemoteCommandRequest, RemoteCommandResult,
    ops::{SecretEnv, SecretValue, TaskAction},
};

use crate::shell::{current_execution_account, execute_command};

const RETENTION: Duration = Duration::from_mins(30);
const SECRET_TTL: Duration = Duration::from_mins(5);
const OUTPUT_BYTES: usize = 512 * 1024;
const MAX_JOBS: usize = 32;
const MAX_RUNNING: usize = 8;
pub(crate) const MAX_TIMEOUT_MS: u64 = 86_400_000;

fn random_id() -> Result<String, String> {
    let mut bytes = [0; 24];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "random ID unavailable")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[derive(Debug)]
struct Grant {
    owner: String,
    target: String,
    expires: Instant,
    value: SecretValue,
}

#[derive(Debug)]
pub(crate) struct Vault(OrderedMutex<HashMap<String, Grant>>);

impl Default for Vault {
    fn default() -> Self {
        Self(OrderedMutex::new(
            HashMap::new(),
            LockRank::TASK_VAULT,
            "tasks::Vault",
        ))
    }
}

fn valid_value(value: &SecretValue) -> bool {
    !value.0.is_empty() && value.0.len() <= 16_384 && !value.0.contains('\0')
}

fn valid_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && !key.as_bytes()[0].is_ascii_digit()
        && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

impl Vault {
    pub(crate) fn put(
        self: &Arc<Self>,
        owner: String,
        target: String,
        value: SecretValue,
    ) -> Result<Value, String> {
        if !valid_value(&value) {
            return Err("expected 1..16384 UTF-8 bytes without NUL on stdin".into());
        }
        let key = format!("secret://{}", random_id()?);
        let mut grants = self.0.lock().expect("vault");
        if grants.len() >= 64 {
            return Err("too many outstanding secrets".into());
        }
        grants.insert(
            key.clone(),
            Grant {
                owner,
                target,
                expires: Instant::now() + SECRET_TTL,
                value,
            },
        );
        let weak = Arc::downgrade(self);
        let expire = key.clone();
        tokio::spawn(async move {
            tokio::time::sleep(SECRET_TTL).await;
            if let Some(vault) = weak.upgrade() {
                vault.0.lock().expect("vault").remove(&expire);
            }
        });
        Ok(json!({"secret_ref":key, "expires_in_seconds":SECRET_TTL.as_secs(), "single_use":true}))
    }

    pub(crate) fn revoke(&self, owner: &str) {
        self.0
            .lock()
            .expect("vault")
            .retain(|_, g| g.owner != owner);
    }

    pub(crate) fn take(
        &self,
        owner: &str,
        target: &str,
        refs: &BTreeMap<String, String>,
    ) -> Result<SecretEnv, String> {
        let mut grants = self.0.lock().expect("vault");
        let mut seen = std::collections::HashSet::new();
        if refs.len() > 8
            || refs.iter().any(|(name, key)| {
                !valid_key(name)
                    || !seen.insert(key)
                    || !key.starts_with("secret://")
                    || !grants.get(key).is_some_and(|g| {
                        g.owner == owner && g.target == target && g.expires > Instant::now()
                    })
            })
        {
            return Err("invalid, expired, reused or unauthorized secret reference".into());
        }
        Ok(refs
            .iter()
            .map(|(name, key)| {
                (
                    name.clone(),
                    grants.remove(key).expect("validated grant").value,
                )
            })
            .collect())
    }
}

pub(crate) fn result_json(result: &RemoteCommandResult) -> Value {
    let status = match result.outcome {
        CommandOutcome::Completed if result.exit_code == Some(0) => "succeeded",
        CommandOutcome::Completed => "command_failed",
        CommandOutcome::Denied => "denied",
        CommandOutcome::Cancelled => "cancelled",
        CommandOutcome::TimedOut => "timed_out",
        CommandOutcome::FailedToStart => "failed_to_start",
        CommandOutcome::DisconnectedUnknown => "disconnected_unknown",
    };
    let mut v = json!(result);
    v["ok"] = json!(status == "succeeded");
    v["status"] = json!(status);
    v
}

#[derive(Default)]
struct Output {
    chunks: VecDeque<(bool, String)>,
    pending: [Vec<u8>; 2],
    bytes: usize,
    first: u64,
}

impl Output {
    fn append(&mut self, err: bool, bytes: &[u8], done: bool) {
        let pending = &mut self.pending[usize::from(err)];
        pending.extend_from_slice(bytes);
        // Preserve incomplete UTF-8 characters across reads of the same pipe.
        let mut end = pending.len();
        if !done {
            let start = end.saturating_sub(4);
            for pos in (start..end).rev() {
                if pending[pos] & 0xc0 != 0x80 {
                    if std::str::from_utf8(&pending[pos..]).is_err_and(|e| e.error_len().is_none())
                    {
                        end = pos;
                    }
                    break;
                }
            }
        }
        if end == 0 {
            return;
        }
        let text = String::from_utf8_lossy(&pending[..end]).into_owned();
        pending.drain(..end);
        self.bytes += text.len();
        self.chunks.push_back((err, text));
        while self.bytes > OUTPUT_BYTES || self.chunks.len() > 1024 {
            self.bytes -= self.chunks.pop_front().expect("nonempty").1.len();
            self.first += 1;
        }
    }

    fn end(&self) -> u64 {
        self.first + self.chunks.len() as u64
    }

    fn read(&self, cursor: u64, limit: u32, value: &mut Value) -> Result<(), String> {
        if cursor > self.end() || !(1..=16).contains(&limit) {
            return Err("invalid output cursor or limit (1..16 chunks)".into());
        }
        let start = cursor.max(self.first);
        let chunks: Vec<_> = self
            .chunks
            .iter()
            .skip((start - self.first) as usize)
            .take(limit as usize)
            .map(|(err, text)| json!({"stream":if *err {"stderr"} else {"stdout"}, "text":text}))
            .collect();
        let next = start + chunks.len() as u64;
        value["truncated"] = json!(cursor < self.first);
        value["next_cursor"] = json!(next);
        value["has_more"] = json!(next < self.end());
        value["chunks"] = Value::Array(chunks);
        Ok(())
    }
}

struct Job {
    id: String,
    owner: (String, String),
    target: String,
    transport: &'static str,
    start: Instant,
    cancel: watch::Sender<bool>,
    private: bool,
    output: Output,
    result: Option<Value>,
}

impl Job {
    fn status(&self) -> Value {
        let mut value = self.result.clone().unwrap_or_else(|| {
            json!({
                "ok":null,"outcome":null,"exit_code":null,
                "status": if *self.cancel.borrow() {"cancelling"} else {"running"},
                "duration_ms":self.start.elapsed().as_millis() as u64,
                "execution_account":current_execution_account(),
                "transport":self.transport,"target_device":self.target,
            })
        });
        value["task_id"] = json!(self.id);
        value["done"] = json!(self.result.is_some());
        value["output_suppressed"] = json!(self.private);
        value["first_cursor"] = json!(self.output.first);
        value["end_cursor"] = json!(self.output.end());
        value
    }
}

type Jobs = VecDeque<Arc<OrderedMutex<Job>>>;

pub(crate) struct Registry(Arc<OrderedMutex<Jobs>>);

impl Default for Registry {
    fn default() -> Self {
        Self(Arc::new(OrderedMutex::new(
            VecDeque::new(),
            LockRank::TASK_REGISTRY,
            "tasks::Registry",
        )))
    }
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TaskRegistry")
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.revoke(None, None);
    }
}

impl Registry {
    pub(crate) fn revoke(&self, peer: Option<&str>, caller: Option<&str>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|job| {
                let job = job
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if peer.is_none_or(|p| p == job.owner.0)
                    && caller.is_none_or(|c| c == job.owner.1)
                {
                    let _ = job.cancel.send(true);
                    false
                } else {
                    true
                }
            });
    }

    pub(crate) fn handle(
        &self,
        owner: (String, String),
        target: String,
        action: TaskAction,
    ) -> Result<Value, String> {
        let mut jobs = self.0.lock().expect("tasks");
        let (id, output, cancel) = match action {
            TaskAction::Start { request, secrets } => {
                return self.start(&mut jobs, owner, target, request, secrets);
            }
            TaskAction::List => {
                let tasks: Vec<_> = jobs
                    .iter()
                    .rev()
                    .filter_map(|j| {
                        let j = j.lock().expect("job");
                        (j.owner == owner).then(|| j.status())
                    })
                    .collect();
                return Ok(json!({"tasks":tasks}));
            }
            TaskAction::Status { task_id } => (task_id, None, false),
            TaskAction::Output {
                task_id,
                cursor,
                limit,
            } => (task_id, Some((cursor, limit)), false),
            TaskAction::Cancel { task_id } => (task_id, None, true),
            TaskAction::Inspect => return Err("inspect must be dispatched separately".into()),
        };
        let job = jobs
            .iter()
            .find_map(|j| {
                let j = j.lock().expect("job");
                (j.id == id && j.owner == owner).then_some(j)
            })
            .ok_or("task not found or expired")?;
        if cancel && job.result.is_none() {
            let _ = job.cancel.send(true);
        }
        let mut value = job.status();
        if let Some((cursor, limit)) = output {
            job.output.read(cursor, limit, &mut value)?;
        }
        Ok(value)
    }

    fn start(
        &self,
        jobs: &mut Jobs,
        owner: (String, String),
        target: String,
        request: RemoteCommandRequest,
        secrets: SecretEnv,
    ) -> Result<Value, String> {
        if !(1..=MAX_TIMEOUT_MS).contains(&request.timeout_ms)
            || request.command.is_empty()
            || secrets.len() > 8
            || secrets
                .iter()
                .any(|(k, v)| !valid_key(k) || !valid_value(v))
        {
            return Err("invalid task request or timeout (1..86400000 ms)".into());
        }
        if jobs
            .iter()
            .filter(|j| j.lock().expect("job").result.is_none())
            .count()
            >= MAX_RUNNING
        {
            return Err("too many running tasks".into());
        }
        if jobs.len() >= MAX_JOBS {
            let i = jobs
                .iter()
                .position(|j| j.lock().expect("job").result.is_some())
                .ok_or("task capacity reached")?;
            jobs.remove(i);
        }
        let id = random_id()?;
        let (cancel, rx) = watch::channel(false);
        let transport = if owner.0 == "local" {
            "local"
        } else {
            "native_quic"
        };
        let job = Arc::new(OrderedMutex::new(
            Job {
                id: id.clone(),
                owner,
                target: target.clone(),
                transport,
                start: Instant::now(),
                cancel,
                private: !secrets.is_empty(),
                output: Output::default(),
                result: None,
            },
            LockRank::TASK_JOB,
            "tasks::Job",
        ));
        let status = job.lock().expect("job").status();
        jobs.push_back(job.clone());
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            let capture = job.clone();
            let cb = Arc::new(move |err, bytes: Vec<u8>| {
                capture
                    .lock()
                    .expect("job")
                    .output
                    .append(err, &bytes, false);
            });
            let mut result =
                execute_command(request, target, transport.into(), rx, cb, Some(secrets)).await;
            result.stdout.clear();
            result.stderr.clear();
            {
                let mut j = job.lock().expect("job");
                j.output.append(false, &[], true);
                j.output.append(true, &[], true);
                let mut status = result_json(&result);
                if let Some(obj) = status.as_object_mut() {
                    obj.remove("stdout");
                    obj.remove("stderr");
                }
                j.result = Some(status);
            }
            drop(job);
            tokio::time::sleep(RETENTION).await;
            if let Some(registry) = weak.upgrade() {
                registry
                    .lock()
                    .expect("tasks")
                    .retain(|j| j.lock().expect("job").id != id);
            }
        });
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn grants_are_scoped_atomic_and_single_use() {
        let vault = Arc::new(Vault::default());
        let value = SecretValue("not-for-debug".to_owned());
        assert!(!format!("{value:?}").contains(&value.0));
        let grant = vault.put("alice".into(), "target".into(), value).unwrap();
        let key = grant["secret_ref"].as_str().unwrap().to_owned();
        let mut refs = BTreeMap::from([("TOKEN".to_owned(), key.clone())]);
        assert!(vault.take("bob", "target", &refs).is_err());
        assert!(vault.take("alice", "other", &refs).is_err());
        refs.insert("ALSO".to_owned(), key.clone());
        assert!(vault.take("alice", "target", &refs).is_err());
        refs.remove("ALSO");
        assert_eq!(
            vault.take("alice", "target", &refs).unwrap()["TOKEN"].0,
            "not-for-debug"
        );
        assert!(vault.take("alice", "target", &refs).is_err());
        let issued = vault
            .put("alice".into(), "target".into(), SecretValue("test".into()))
            .unwrap();
        let key = issued["secret_ref"].as_str().unwrap();
        vault.0.lock().unwrap().get_mut(key).unwrap().expires = Instant::now();
        refs.insert("TOKEN".to_owned(), key.to_owned());
        assert!(vault.take("alice", "target", &refs).is_err());
    }

    #[test]
    fn output_splits_unicode_tracks_streams_and_handles_expired_cursors() {
        let mut out = Output::default();
        let utf8 = "机器".as_bytes();
        out.append(false, &utf8[..2], false);
        out.append(true, b"warning", false);
        out.append(false, &utf8[2..], false);
        let mut result = json!({});
        out.read(0, 1, &mut result).unwrap();
        assert_eq!(result["chunks"][0]["stream"], "stderr");
        assert_eq!(result["next_cursor"], 1);
        assert_eq!(result["has_more"], true);
        out.read(1, 16, &mut result).unwrap();
        assert_eq!(result["chunks"][0]["text"], "机器");
        for _ in 0..140 {
            out.append(false, &[b'x'; 4096], false);
        }
        out.read(0, 2, &mut result).unwrap();
        assert_eq!(result["truncated"], true);
        assert_eq!(result["next_cursor"], out.first + 2);
        assert!(out.read(u64::MAX, 2, &mut result).is_err());
        assert!(out.read(0, 0, &mut result).is_err());
    }

    #[tokio::test]
    async fn cancelled_and_timed_out_tasks_stop_children_and_finish() {
        let tasks = Registry::default();
        let call = |action| {
            tasks
                .handle(("local".into(), "client".into()), "desk".into(), action)
                .unwrap()
        };
        for cancel in [true, false] {
            let job = call(TaskAction::Start {
                request: RemoteCommandRequest {
                    request_id: 0,
                    use_shell: true,
                    args: vec![],
                    cwd: None,
                    timeout_ms: if cancel { 600_000 } else { 100 },
                    command: if cfg!(windows) {
                        "Start-Sleep 30"
                    } else {
                        "sleep 30; echo never"
                    }
                    .into(),
                },
                secrets: SecretEnv::new(),
            });
            let task_id = job["task_id"].as_str().unwrap().to_owned();
            if cancel {
                call(TaskAction::Cancel {
                    task_id: task_id.clone(),
                });
            }
            let status = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let status = call(TaskAction::Status {
                        task_id: task_id.clone(),
                    });
                    if status["done"] == true {
                        break status;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(status["ok"], false);
            assert_eq!(
                status["status"],
                if cancel { "cancelled" } else { "timed_out" }
            );
        }
        tasks.revoke(None, None);
        assert_eq!(call(TaskAction::List)["tasks"], json!([]));
    }
}
