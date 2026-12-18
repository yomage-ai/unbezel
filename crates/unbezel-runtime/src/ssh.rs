//! P1 Standard SSH host discovery (`~/.ssh/config`), single-command execution, and SCP file transfer.
//!
//! Reuses the user's existing SSH config, authentication, and strict host-key verification so
//! SSH-configured hosts can participate in Unbezel without installing any agent on the remote host.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use tokio::{process::Command, sync::watch};
use unbezel_proto::{
    CommandOutcome, DenialReason, FileOpResponse, OverwritePolicy, RemoteCommandResult,
};

use crate::shell::{commit_staged_file, current_execution_account};

const DEFAULT_SSH_TIMEOUT_MS: u64 = 30_000;
const MAX_SSH_TIMEOUT_MS: u64 = 300_000;

/// Host entry parsed from the user's `~/.ssh/config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshHostEntry {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<String>,
}

/// Returns the user's default SSH config path (`~/.ssh/config`).
pub fn default_ssh_config_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(std::env::temp_dir, PathBuf::from);
    home.join(".ssh").join("config")
}

/// Lists non-wildcard SSH host aliases from `~/.ssh/config`.
pub fn list_ssh_hosts() -> Vec<SshHostEntry> {
    let path = default_ssh_config_path();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    parse_ssh_config(&raw)
}

/// Parses OpenSSH config text into concrete [`SshHostEntry`] records (ignoring wildcard/negated patterns).
pub fn parse_ssh_config(raw: &str) -> Vec<SshHostEntry> {
    let mut entries: Vec<SshHostEntry> = Vec::new();
    let mut active_indices: Vec<usize> = Vec::new();

    for line in raw.lines() {
        let stripped = line.split('#').next().unwrap_or("").trim();
        if stripped.is_empty() {
            continue;
        }
        let mut parts = stripped.splitn(2, |c: char| c.is_whitespace() || c == '=');
        let Some(key) = parts.next() else {
            continue;
        };
        let value = parts
            .next()
            .unwrap_or("")
            .trim()
            .trim_start_matches('=')
            .trim();
        if value.is_empty() {
            continue;
        }

        if key.eq_ignore_ascii_case("Host") {
            active_indices.clear();
            for alias in value.split_whitespace() {
                if alias.contains('*') || alias.contains('?') || alias.starts_with('!') {
                    continue;
                }
                if let Some(pos) = entries.iter().position(|e| e.alias == alias) {
                    active_indices.push(pos);
                } else {
                    let idx = entries.len();
                    entries.push(SshHostEntry {
                        alias: alias.to_owned(),
                        hostname: None,
                        user: None,
                        port: None,
                        identity_file: None,
                    });
                    active_indices.push(idx);
                }
            }
            continue;
        }

        for &idx in &active_indices {
            if let Some(entry) = entries.get_mut(idx) {
                if key.eq_ignore_ascii_case("HostName") && entry.hostname.is_none() {
                    entry.hostname = Some(value.to_owned());
                } else if key.eq_ignore_ascii_case("User") && entry.user.is_none() {
                    entry.user = Some(value.to_owned());
                } else if key.eq_ignore_ascii_case("Port") && entry.port.is_none() {
                    entry.port = value.parse::<u16>().ok();
                } else if key.eq_ignore_ascii_case("IdentityFile") && entry.identity_file.is_none() {
                    entry.identity_file = Some(value.to_owned());
                }
            }
        }
    }

    entries
}

/// Resolves the effective SSH target specification (`ssh:<alias>` or bare `<alias>`/`user@host`).
pub fn strip_ssh_prefix(target: &str) -> Option<&str> {
    target.trim().strip_prefix("ssh:")
}

/// Executes a single command over standard `ssh`, preserving existing `~/.ssh/config`,
/// authentication, and host-key verification (`BatchMode=yes`).
#[allow(clippy::too_many_lines)]
pub async fn run_ssh_command(
    request_id: u64,
    host: &str,
    command: &str,
    cwd: Option<&str>,
    timeout_ms: u64,
    mut cancel_rx: Option<watch::Receiver<bool>>,
) -> RemoteCommandResult {
    let started = Instant::now();
    let timeout_ms = if timeout_ms == 0 {
        DEFAULT_SSH_TIMEOUT_MS
    } else {
        timeout_ms.min(MAX_SSH_TIMEOUT_MS)
    };
    let execution_account = resolve_ssh_account(host);
    let remote_cmd = match cwd.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => format!("cd {} && {command}", shell_quote_posix(dir)),
        None => command.to_owned(),
    };

    let mut proc = Command::new("ssh");
    proc.args([
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        "--",
        host,
        &remote_cmd,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let child = match proc.spawn() {
        Ok(c) => c,
        Err(e) => {
            return RemoteCommandResult {
                request_id,
                target_device: format!("ssh:{host}"),
                transport: "ssh".to_owned(),
                execution_account,
                outcome: CommandOutcome::FailedToStart,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: started.elapsed().as_millis() as u64,
                denial_reason: None,
                error: Some(format!("failed to invoke `ssh`: {e}")),
            };
        }
    };

    let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(deadline);

    let wait_future = child.wait_with_output();
    tokio::pin!(wait_future);

    tokio::select! {
        res = &mut wait_future => match res {
            Ok(out) => RemoteCommandResult {
                request_id,
                target_device: format!("ssh:{host}"),
                transport: "ssh".to_owned(),
                execution_account,
                outcome: CommandOutcome::Completed,
                exit_code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                duration_ms: started.elapsed().as_millis() as u64,
                denial_reason: None,
                error: None,
            },
            Err(e) => RemoteCommandResult {
                request_id,
                target_device: format!("ssh:{host}"),
                transport: "ssh".to_owned(),
                execution_account,
                outcome: CommandOutcome::FailedToStart,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: started.elapsed().as_millis() as u64,
                denial_reason: None,
                error: Some(format!("ssh execution failed: {e}")),
            },
        },
        () = &mut deadline => RemoteCommandResult {
            request_id,
            target_device: format!("ssh:{host}"),
            transport: "ssh".to_owned(),
            execution_account,
            outcome: CommandOutcome::TimedOut,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: started.elapsed().as_millis() as u64,
            denial_reason: None,
            error: Some(format!("ssh command timed out after {timeout_ms}ms")),
        },
        () = async {
            if let Some(ref mut rx) = cancel_rx {
                loop {
                    if *rx.borrow() {
                        break;
                    }
                    if rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            } else {
                std::future::pending::<()>().await;
            }
        } => RemoteCommandResult {
            request_id,
            target_device: format!("ssh:{host}"),
            transport: "ssh".to_owned(),
            execution_account,
            outcome: CommandOutcome::Cancelled,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: started.elapsed().as_millis() as u64,
            denial_reason: None,
            error: Some("ssh command cancelled".to_owned()),
        },
    }
}

/// Pushes a local file to an SSH host using standard `scp` with local BLAKE3 digest calculation.
pub async fn ssh_push_file(
    request_id: u64,
    host: &str,
    local_path: &Path,
    remote_path: &str,
    overwrite: OverwritePolicy,
) -> Result<FileOpResponse, String> {
    let bytes = tokio::fs::read(local_path)
        .await
        .map_err(|e| format!("read local file `{}` failed: {e}", local_path.display()))?;
    let hash_hex = blake3::hash(&bytes).to_hex().to_string();

    if overwrite == OverwritePolicy::FailIfExists {
        let check = run_ssh_command(
            request_id,
            host,
            &format!("test ! -e {}", shell_quote_posix(remote_path)),
            None,
            10_000,
            None,
        )
        .await;
        if check.outcome == CommandOutcome::Completed && check.exit_code != Some(0) {
            return Ok(FileOpResponse {
                request_id,
                ok: false,
                path: remote_path.to_owned(),
                bytes_len: 0,
                blake3_hex: None,
                denial_reason: Some(DenialReason::UserDenied),
                error: Some(format!(
                    "remote file `{remote_path}` already exists (overwrite policy is fail_if_exists)"
                )),
            });
        }
    }

    let dest = format!("{host}:{remote_path}");
    let out = Command::new("scp")
        .args(["-B", "-o", "BatchMode=yes", "--"])
        .arg(local_path)
        .arg(&dest)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("failed to run `scp`: {e}"))?;

    if !out.status.success() {
        return Ok(FileOpResponse {
            request_id,
            ok: false,
            path: remote_path.to_owned(),
            bytes_len: 0,
            blake3_hex: None,
            denial_reason: None,
            error: Some(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
        });
    }

    Ok(FileOpResponse {
        request_id,
        ok: true,
        path: remote_path.to_owned(),
        bytes_len: bytes.len() as u64,
        blake3_hex: Some(hash_hex),
        denial_reason: None,
        error: None,
    })
}

/// Pulls a file from an SSH host via `scp` into a staging temp file, computes BLAKE3, and commits atomically.
pub async fn ssh_pull_file(
    request_id: u64,
    host: &str,
    remote_path: &str,
    local_path: &Path,
    overwrite: OverwritePolicy,
) -> Result<FileOpResponse, String> {
    if overwrite == OverwritePolicy::FailIfExists
        && tokio::fs::try_exists(local_path).await.unwrap_or(false)
    {
        return Ok(FileOpResponse {
            request_id,
            ok: false,
            path: local_path.display().to_string(),
            bytes_len: 0,
            blake3_hex: None,
            denial_reason: Some(DenialReason::UserDenied),
            error: Some(format!(
                "local destination `{}` already exists (overwrite policy is fail_if_exists)",
                local_path.display()
            )),
        });
    }

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let staged = std::env::temp_dir().join(format!(".unbezel-scp-{request_id}-{nonce}.part"));
    let src = format!("{host}:{remote_path}");

    let out = Command::new("scp")
        .args(["-B", "-o", "BatchMode=yes", "--", &src])
        .arg(&staged)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("failed to run `scp`: {e}"))?;

    if !out.status.success() {
        let _ = tokio::fs::remove_file(&staged).await;
        return Ok(FileOpResponse {
            request_id,
            ok: false,
            path: local_path.display().to_string(),
            bytes_len: 0,
            blake3_hex: None,
            denial_reason: None,
            error: Some(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
        });
    }

    let bytes = tokio::fs::read(&staged)
        .await
        .map_err(|e| format!("read staged scp file failed: {e}"))?;
    let hash_hex = blake3::hash(&bytes).to_hex().to_string();

    if let Err((reason, err)) = commit_staged_file(&staged, local_path, overwrite).await {
        return Ok(FileOpResponse {
            request_id,
            ok: false,
            path: local_path.display().to_string(),
            bytes_len: 0,
            blake3_hex: None,
            denial_reason: Some(reason),
            error: Some(err),
        });
    }

    Ok(FileOpResponse {
        request_id,
        ok: true,
        path: local_path.display().to_string(),
        bytes_len: bytes.len() as u64,
        blake3_hex: Some(hash_hex),
        denial_reason: None,
        error: None,
    })
}

fn resolve_ssh_account(host: &str) -> String {
    if let Some((user, _)) = host.split_once('@')
        && !user.is_empty()
    {
        return user.to_owned();
    }
    if let Some(entry) = list_ssh_hosts().into_iter().find(|e| e.alias == host)
        && let Some(user) = entry.user
    {
        return user;
    }
    current_execution_account()
}

fn shell_quote_posix(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_config_skipping_wildcards() {
        let cfg = r"
# comment
Host *
    ServerAliveInterval 60

Host win-dev build-box
    HostName 192.168.2.223
    User byc30
    Port 2222
    IdentityFile ~/.ssh/id_ed25519

Host *.internal
    User ops
";
        let hosts = parse_ssh_config(cfg);
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].alias, "win-dev");
        assert_eq!(hosts[0].hostname.as_deref(), Some("192.168.2.223"));
        assert_eq!(hosts[0].user.as_deref(), Some("byc30"));
        assert_eq!(hosts[0].port, Some(2222));
        assert_eq!(hosts[1].alias, "build-box");
    }
}
