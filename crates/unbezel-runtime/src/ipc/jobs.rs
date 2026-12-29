//! Authenticated local entry point for native desktop jobs. Resolve the peer
//! once per call, then pin both the connection generation and the TLS identity.
use std::{collections::BTreeMap, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use unbezel_proto::{
    CallerIdentity, CallerKind, DeviceId, DeviceInfo, RemoteCommandRequest,
    ops::{SecretValue, TaskAction},
};

use super::{DaemonControlState, ResolvedTarget, infer_denial_reason, resolve_target};
use crate::{DeskHubClient, HubCommand, tasks::MAX_TIMEOUT_MS};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskOperation {
    Inspect,
    PutSecret {
        for_caller: String,
        value: SecretValue,
    },
    Start {
        command: String,
        cwd: Option<String>,
        timeout_ms: Option<u64>,
        use_shell: bool,
        background: bool,
        secret_env: BTreeMap<String, String>,
    },
    List,
    Status {
        task_id: String,
    },
    Output {
        task_id: String,
        cursor: u64,
        limit: u32,
    },
    Cancel {
        task_id: String,
    },
}

impl TaskOperation {
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Inspect => "inspect",
            Self::PutSecret { .. } => "secret_put",
            Self::Start { .. } => "task_start",
            Self::List => "task_list",
            Self::Status { .. } => "task_status",
            Self::Output { .. } => "task_output",
            Self::Cancel { .. } => "task_cancel",
        }
    }
}

pub(super) async fn summary(state: &DaemonControlState) -> Result<Value, String> {
    fn row(dev: &DeviceInfo, fp: &str) -> Value {
        json!({"id":dev.id,"name":dev.name,"platform":dev.platform,"fingerprint":fp,"online":true})
    }
    let local = state.local_device.read().await.clone();
    let mut local = row(&local, &state.local_fingerprint.read().await);
    local["target"] = json!("local");
    let mut peers = Vec::new();
    if let Some(hub) = state.active_hub.read().await.clone() {
        for peer in hub.list_peers().await? {
            if !peer.connected {
                continue;
            }
            let mut device = row(&peer.device, &peer.fingerprint);
            device["target"] = json!(format!("fp:{}", peer.fingerprint));
            peers.push(device);
        }
    } else if let Some(peer) = state.active_peer.read().await.clone() {
        let mut device = row(peer.remote_device(), "");
        device["target"] = json!(peer.remote_device().id);
        peers.push(device);
    }
    Ok(json!({"local":local,"peers":peers,"connected":!peers.is_empty()}))
}

struct Endpoint {
    id: String,
    fingerprint: String,
    remote: Option<DeskHubClient>,
}

impl Endpoint {
    async fn resolve(state: &DaemonControlState, target: &str) -> Result<Self, String> {
        if target.trim().is_empty() || target.starts_with("ssh:") {
            return Err("platform_unsupported: specify local or a native desktop target".into());
        }
        match resolve_target(state, target, false).await?.0 {
            ResolvedTarget::Local => Ok(Self {
                id: state.local_device.read().await.id.to_string(),
                fingerprint: "local".into(),
                remote: None,
            }),
            ResolvedTarget::HubRemote(hub, id) => {
                let (tx, rx) = oneshot::channel();
                hub.send(HubCommand::TaskEndpoint {
                    target: id.clone(),
                    reply: tx,
                })?;
                let fingerprint = receive(rx).await?;
                Ok(Self {
                    id: id.to_string(),
                    fingerprint,
                    remote: Some(hub),
                })
            }
            _ => Err("platform_unsupported: requires native desktop task support".into()),
        }
    }

    async fn authorize_secrets(&self, state: &DaemonControlState) -> Result<(), String> {
        let allowed = if let Some(hub) = &self.remote {
            let report = hub
                .remote_capabilities(DeviceId::new(self.id.clone()))
                .await?;
            report.trusted && !report.identity_changed && report.policy.command_exec
        } else {
            state.permission_policy.read().await.command_exec
        };
        if !allowed {
            return Err("user_denied: credential injection requires command permission".into());
        }
        Ok(())
    }

    async fn call(
        &self,
        state: &DaemonControlState,
        caller: &CallerIdentity,
        action: TaskAction,
    ) -> Result<Value, String> {
        let owner = format!("{:?}:{}", caller.kind, caller.caller_id);
        if let Some(hub) = &self.remote {
            let (tx, rx) = oneshot::channel();
            hub.send(HubCommand::TaskRpc {
                target: DeviceId::new(self.id.clone()),
                fingerprint: self.fingerprint.clone(),
                caller: owner,
                action: Box::new(action),
                reply: tx,
            })?;
            let body = receive(rx).await?;
            return serde_json::from_str(&body).map_err(|_| "invalid task response".into());
        }
        let policy = state.permission_policy.read().await;
        if !policy.command_exec {
            return Err("user_denied: command execution disabled".to_owned());
        }
        if matches!(action, TaskAction::Inspect) {
            drop(policy);
            return crate::inspect::inspect(self.id.clone()).await;
        }
        state
            .jobs
            .handle(("local".to_owned(), owner), self.id.clone(), action)
    }
}

async fn receive(rx: oneshot::Receiver<Result<String, String>>) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(22), rx)
        .await
        .map_err(|_| "task request timed out, check task list before retrying")?
        .map_err(|_| "device_offline: connection changed during task request")?
}

async fn invoke(
    state: &DaemonControlState,
    caller: &CallerIdentity,
    target: &str,
    op: TaskOperation,
) -> Result<Value, String> {
    let endpoint = Endpoint::resolve(state, target).await?;
    let mut wait = false;
    let action = match op {
        TaskOperation::PutSecret { for_caller, value } => {
            if caller.kind != CallerKind::Cli || for_caller.is_empty() || for_caller.len() > 220 {
                return Err(
                    "user_denied: secret input requires a CLI provider and recipient".into(),
                );
            }
            if state.audit.revoked_caller_ids().contains(&for_caller) {
                return Err("caller_revoked: credential recipient revoked".into());
            }
            endpoint.authorize_secrets(state).await?;
            let kind = if for_caller.starts_with("mcp:") {
                CallerKind::McpClient
            } else {
                CallerKind::Cli
            };
            return state.vault.put(
                format!("{kind:?}:{for_caller}"),
                endpoint.fingerprint,
                value,
            );
        }
        TaskOperation::Start {
            command,
            cwd,
            timeout_ms,
            use_shell,
            background,
            secret_env,
        } => {
            let timeout_ms = timeout_ms.unwrap_or(if background { 3_600_000 } else { 30_000 });
            if !(1..=MAX_TIMEOUT_MS).contains(&timeout_ms)
                || command.trim().is_empty()
                || command.len() > 256 * 1024
                || cwd.as_ref().is_some_and(|s| s.len() > 8192)
                || (!background && secret_env.is_empty())
            {
                return Err("invalid managed command, working directory or timeout".into());
            }
            if !secret_env.is_empty() {
                endpoint.authorize_secrets(state).await?;
            }
            let secrets = state.vault.take(
                &format!("{:?}:{}", caller.kind, caller.caller_id),
                &endpoint.fingerprint,
                &secret_env,
            )?;
            wait = !background;
            TaskAction::Start {
                request: RemoteCommandRequest {
                    request_id: 0,
                    command,
                    args: vec![],
                    cwd,
                    timeout_ms,
                    use_shell,
                },
                secrets,
            }
        }
        TaskOperation::List => TaskAction::List,
        TaskOperation::Status { task_id } => TaskAction::Status { task_id },
        TaskOperation::Output {
            task_id,
            cursor,
            limit,
        } => TaskAction::Output {
            task_id,
            cursor,
            limit,
        },
        TaskOperation::Cancel { task_id } => TaskAction::Cancel { task_id },
        TaskOperation::Inspect => {
            let mut info = endpoint.call(state, caller, TaskAction::Inspect).await?;
            if !info.is_object() {
                return Err("invalid inspect response".into());
            }
            info["fingerprint"] = if endpoint.remote.is_some() {
                json!(endpoint.fingerprint)
            } else {
                json!(*state.local_fingerprint.read().await)
            };
            info["id"] = json!(endpoint.id);
            return Ok(info);
        }
    };
    let result = endpoint.call(state, caller, action).await?;
    if wait {
        return wait_for_private_result(&endpoint, state, caller, result).await;
    }
    Ok(result)
}

async fn wait_for_private_result(
    endpoint: &Endpoint,
    state: &DaemonControlState,
    caller: &CallerIdentity,
    mut result: Value,
) -> Result<Value, String> {
    let task_id = result["task_id"]
        .as_str()
        .ok_or("missing task id")?
        .to_owned();
    let mut delay = Duration::from_millis(100);
    while result["done"] == false {
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(2));
        if state.audit.revoked_caller_ids().contains(&caller.caller_id) {
            return Err("caller_revoked: caller access revoked".into());
        }
        result = endpoint
            .call(
                state,
                caller,
                TaskAction::Status {
                    task_id: task_id.clone(),
                },
            )
            .await?;
    }
    result["stdout"] = json!("");
    result["stderr"] = json!("");
    Ok(result)
}

pub(super) async fn dispatch(
    state: &DaemonControlState,
    caller: &CallerIdentity,
    target: &str,
    op: TaskOperation,
) -> Result<Value, String> {
    let name = op.name();
    let result = invoke(state, caller, target, op).await;
    let denial = result.as_ref().err().and_then(|e| infer_denial_reason(e));
    let ok = result
        .as_ref()
        .is_ok_and(|v| name != "task_start" || v["ok"] != false);
    state.audit.record_activity(
        caller,
        target,
        name,
        None,
        if target == "local" {
            "local"
        } else {
            "native_quic"
        },
        ok,
        denial,
        if ok { "accepted" } else { "unsuccessful" },
    );
    result
}
