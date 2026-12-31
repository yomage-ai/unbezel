//! P0 capability evaluation + P1 native command execution and authorized-root atomic file operations.

use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::watch,
};
use unbezel_core::OrderedMutex;
use unbezel_platform::{CustomCommandSupport, InputInjector};
use unbezel_proto::{
    CapabilityKind, CapabilityStatus, CommandOutcome, ControlMessage, DenialReason,
    DeviceCapabilityReport, DeviceInfo, FileOpResponse, FileReadRequest, FileWritePrepareRequest,
    OverwritePolicy, PermissionPolicy, Platform, RemoteCommandRequest, RemoteCommandResult,
};
use unbezel_transport::{PeerSession, storage::move_file_async};

/// Maximum bytes retained per stream (`stdout` / `stderr`) in a single command result.
const MAX_CAPTURE_BYTES: usize = 512 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 300_000;

/// Returns the current OS execution account name (for P1 audit & result reporting).
pub fn current_execution_account() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".to_owned())
}

/// Evaluates effective local capabilities combining platform support, OS privacy permissions,
/// and user-configured [`PermissionPolicy`].
pub fn build_local_capability_report(
    device: &DeviceInfo,
    fingerprint: &str,
    policy: &PermissionPolicy,
) -> DeviceCapabilityReport {
    build_local_capability_report_with_shell(
        device,
        fingerprint,
        policy,
        &CustomCommandSupport::Default,
    )
}

/// Evaluates effective local capabilities including optional custom remote shell support
/// (such as Android built-in Enhanced Mode).
pub fn build_local_capability_report_with_shell(
    device: &DeviceInfo,
    fingerprint: &str,
    policy: &PermissionPolicy,
    shell_support: &CustomCommandSupport,
) -> DeviceCapabilityReport {
    let os_perms = unbezel_platform::check_os_permissions();
    let is_mobile = matches!(device.platform, Platform::Ios | Platform::Android);
    let is_ios = device.platform == Platform::Ios;

    let capabilities = vec![
        eval_screenshot(policy, os_perms.screen_recording),
        eval_input(policy, is_ios, os_perms.accessibility),
        eval_clipboard(policy),
        eval_file_read(policy),
        eval_file_write(policy),
        eval_command_exec(policy, is_mobile, shell_support),
    ];

    DeviceCapabilityReport {
        device_id: device.id.clone(),
        platform: device.platform,
        fingerprint: fingerprint.to_owned(),
        trusted: true,
        identity_changed: false,
        policy: policy.clone(),
        capabilities,
    }
}

/// Keep the configured policy intact. Older peers ignore this optional status
/// detail. Never infer a remote inbox from the controlling machine's home.
pub(crate) fn describe_file_scope(report: &mut DeviceCapabilityReport, inbox: &Path) {
    if report
        .policy
        .allowed_file_roots
        .iter()
        .all(|r| r.trim().is_empty())
    {
        for cap in &mut report.capabilities {
            if cap.available
                && matches!(
                    cap.capability,
                    CapabilityKind::FileRead | CapabilityKind::FileWrite
                )
            {
                cap.detail = Some(format!("inbox_only:{}", inbox.display()));
            }
        }
    }
}

fn eval_screenshot(policy: &PermissionPolicy, os_granted: bool) -> CapabilityStatus {
    if !os_granted {
        return CapabilityStatus {
            capability: CapabilityKind::Screenshot,
            available: false,
            reason: Some(DenialReason::OsPermissionMissing),
            detail: Some("OS Screen Recording permission not granted".to_owned()),
        };
    }
    if !policy.screenshot {
        return CapabilityStatus {
            capability: CapabilityKind::Screenshot,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some("remote screenshot disabled in local permission policy".to_owned()),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::Screenshot,
        available: true,
        reason: None,
        detail: None,
    }
}

fn eval_input(policy: &PermissionPolicy, is_ios: bool, os_granted: bool) -> CapabilityStatus {
    if is_ios {
        return CapabilityStatus {
            capability: CapabilityKind::Input,
            available: false,
            reason: Some(DenialReason::PlatformUnsupported),
            detail: Some("iOS/iPadOS sandbox does not allow system-wide input injection".to_owned()),
        };
    }
    if !os_granted {
        return CapabilityStatus {
            capability: CapabilityKind::Input,
            available: false,
            reason: Some(DenialReason::OsPermissionMissing),
            detail: Some("OS Accessibility permission not granted".to_owned()),
        };
    }
    if !policy.input {
        return CapabilityStatus {
            capability: CapabilityKind::Input,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some("remote input disabled in local permission policy".to_owned()),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::Input,
        available: true,
        reason: None,
        detail: None,
    }
}

fn eval_clipboard(policy: &PermissionPolicy) -> CapabilityStatus {
    if !policy.clipboard {
        return CapabilityStatus {
            capability: CapabilityKind::Clipboard,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some("remote clipboard disabled in local permission policy".to_owned()),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::Clipboard,
        available: true,
        reason: None,
        detail: None,
    }
}

fn eval_file_read(policy: &PermissionPolicy) -> CapabilityStatus {
    if !policy.file_read {
        return CapabilityStatus {
            capability: CapabilityKind::FileRead,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some("remote file read disabled in local permission policy".to_owned()),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::FileRead,
        available: true,
        reason: None,
        detail: None,
    }
}

fn eval_file_write(policy: &PermissionPolicy) -> CapabilityStatus {
    if !policy.file_write {
        return CapabilityStatus {
            capability: CapabilityKind::FileWrite,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some("remote file write disabled in local permission policy".to_owned()),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::FileWrite,
        available: true,
        reason: None,
        detail: None,
    }
}

fn eval_command_exec(
    policy: &PermissionPolicy,
    is_mobile: bool,
    shell_support: &CustomCommandSupport,
) -> CapabilityStatus {
    match shell_support {
        CustomCommandSupport::Unavailable(detail) => {
            return CapabilityStatus {
                capability: CapabilityKind::CommandExec,
                available: false,
                reason: Some(DenialReason::OsPermissionMissing),
                detail: Some(detail.clone()),
            };
        }
        CustomCommandSupport::Default if is_mobile => {
            return CapabilityStatus {
                capability: CapabilityKind::CommandExec,
                available: false,
                reason: Some(DenialReason::PlatformUnsupported),
                detail: Some(
                    "native shell execution is not supported on mobile platforms".to_owned(),
                ),
            };
        }
        CustomCommandSupport::Default | CustomCommandSupport::Available => {}
    }
    if !policy.command_exec {
        return CapabilityStatus {
            capability: CapabilityKind::CommandExec,
            available: false,
            reason: Some(DenialReason::UserDenied),
            detail: Some(
                "native remote command execution is disabled by default (enable explicitly)"
                    .to_owned(),
            ),
        };
    }
    CapabilityStatus {
        capability: CapabilityKind::CommandExec,
        available: true,
        reason: None,
        detail: None,
    }
}

/// Validates that `raw_path` resolves strictly inside one of the authorized roots
/// (or `fallback_inbox` when `allowed_roots` is empty), blocking `..` traversal and symlink escapes.
pub fn validate_authorized_path(
    raw_path: &str,
    allowed_roots: &[String],
    fallback_inbox: &Path,
) -> Result<PathBuf, (DenialReason, String)> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err((
            DenialReason::PathOutOfBounds,
            "file path must not be empty".to_owned(),
        ));
    }

    let raw = Path::new(trimmed);
    for comp in raw.components() {
        if matches!(comp, Component::ParentDir) {
            return Err((
                DenialReason::PathOutOfBounds,
                format!("path traversal (`..`) rejected: `{trimmed}`"),
            ));
        }
    }

    let mut roots: Vec<PathBuf> = allowed_roots
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if roots.is_empty() {
        let _ = std::fs::create_dir_all(fallback_inbox);
        roots.push(fallback_inbox.to_path_buf());
    }

    let canonical_roots: Vec<PathBuf> = roots
        .iter()
        .filter_map(|r| std::fs::canonicalize(r).ok())
        .collect();
    if canonical_roots.is_empty() {
        return Err((
            DenialReason::PathOutOfBounds,
            "no existing authorized file root is configured on target device".to_owned(),
        ));
    }

    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        canonical_roots[0].join(raw)
    };

    let resolved = canonicalize_with_nonexistent_tail(&candidate).map_err(|e| {
        (
            DenialReason::PathOutOfBounds,
            format!("cannot resolve path `{trimmed}`: {e}"),
        )
    })?;

    for root in &canonical_roots {
        if resolved.starts_with(root) {
            return Ok(resolved);
        }
    }

    let allowed_desc: Vec<String> = canonical_roots
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    Err((
        DenialReason::PathOutOfBounds,
        format!(
            "path `{}` is outside authorized roots [{}]",
            resolved.display(),
            allowed_desc.join(", ")
        ),
    ))
}

fn canonicalize_with_nonexistent_tail(path: &Path) -> std::io::Result<PathBuf> {
    if path.exists() {
        return std::fs::canonicalize(path);
    }
    let mut missing = Vec::new();
    let mut cur = path;
    loop {
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        }
        let Some(parent) = cur.parent() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no existing ancestor directory",
            ));
        };
        if parent.exists() {
            let mut base = std::fs::canonicalize(parent)?;
            for seg in missing.into_iter().rev() {
                base.push(seg);
            }
            return Ok(base);
        }
        cur = parent;
    }
}

/// Atomically lands a verified `staged_path` at `dest_path` respecting [`OverwritePolicy`].
/// On any failure, deletes `staged_path` and leaves `dest_path` untouched (never leaves partial files).
pub async fn commit_staged_file(
    staged_path: &Path,
    dest_path: &Path,
    overwrite: OverwritePolicy,
) -> Result<(), (DenialReason, String)> {
    if let Some(parent) = dest_path.parent()
        && let Err(e) = tokio::fs::create_dir_all(parent).await
    {
        let _ = tokio::fs::remove_file(staged_path).await;
        return Err((
            DenialReason::PathOutOfBounds,
            format!("create parent directory failed: {e}"),
        ));
    }

    let replace = overwrite == OverwritePolicy::Overwrite;
    move_file_async(staged_path, dest_path, replace)
        .await
        .map_err(|e| {
            if !replace && e.kind() == std::io::ErrorKind::AlreadyExists {
                return (
                    DenialReason::UserDenied,
                    format!(
                        "destination `{}` already exists (overwrite policy is fail_if_exists)",
                        dest_path.display()
                    ),
                );
            }
            (
                DenialReason::PathOutOfBounds,
                format!("commit destination file failed: {e}"),
            )
        })
}

/// Executes a single command locally with separate `stdout`/`stderr`, timeout, and cancellation.
#[allow(clippy::too_many_lines)]
pub async fn execute_local_command<F>(
    req: RemoteCommandRequest,
    target_device: String,
    transport: String,
    cancel_rx: watch::Receiver<bool>,
    on_output: Arc<F>,
) -> RemoteCommandResult
where
    F: Fn(bool, Vec<u8>) + Send + Sync + 'static,
{
    execute_command(req, target_device, transport, cancel_rx, on_output, None).await
}

/// Managed jobs are validated by the task registry and have their own timeout budget.
#[allow(clippy::too_many_lines)]
pub(crate) async fn execute_command<F>(
    req: RemoteCommandRequest,
    target_device: String,
    transport: String,
    mut cancel_rx: watch::Receiver<bool>,
    on_output: Arc<F>,
    managed: Option<unbezel_proto::ops::SecretEnv>,
) -> RemoteCommandResult
where
    F: Fn(bool, Vec<u8>) + Send + Sync + 'static,
{
    let started = Instant::now();
    let account = current_execution_account();
    let timeout_ms = if req.timeout_ms == 0 {
        DEFAULT_TIMEOUT_MS
    } else if managed.is_some() {
        req.timeout_ms
    } else {
        req.timeout_ms.min(MAX_TIMEOUT_MS)
    };

    let mut cmd = if req.use_shell {
        #[cfg(target_os = "windows")]
        {
            let mut c = Command::new("powershell");
            // Windows PowerShell 5 defaults to the OEM code page on pipes and
            // UTF-16LE for redirection. Normalize the child process only.
            let script = format!(
                "[Console]::OutputEncoding = $OutputEncoding = [Text.UTF8Encoding]::new($false); \
                 $PSDefaultParameterValues['Out-File:Encoding']='utf8'; {}",
                req.command
            );
            c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
            c.env("PYTHONIOENCODING", "utf-8");
            c
        }
        #[cfg(not(target_os = "windows"))]
        {
            let mut c = Command::new("/bin/sh");
            c.args(["-c", &req.command]);
            c
        }
    } else {
        let mut c = Command::new(&req.command);
        c.args(&req.args);
        c
    };

    if let Some(ref cwd) = req.cwd
        && !cwd.trim().is_empty()
    {
        cmd.current_dir(cwd.trim());
    }
    // Suppress both streams at the source for credentialed jobs, including partial,
    // transformed and interleaved echoes. Do not route raw bytes to a callback.
    let private = managed.as_ref().is_some_and(|env| !env.is_empty());
    if let Some(env) = &managed {
        for (name, value) in env {
            cmd.env(name, &value.0);
        }
    }
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.stdin(Stdio::null())
        .stdout(if private {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stderr(if private {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return RemoteCommandResult {
                request_id: req.request_id,
                target_device,
                transport,
                execution_account: account,
                outcome: CommandOutcome::FailedToStart,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: started.elapsed().as_millis() as u64,
                denial_reason: None,
                error: Some(format!("failed to spawn command: {e}")),
            };
        }
    };

    drop(cmd);
    drop(managed);
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let (exited, rx) = watch::channel(false);
    let stdout_task = tokio::spawn(drain_pipe(
        stdout_pipe,
        false,
        Arc::clone(&on_output),
        rx.clone(),
    ));
    let stderr_task = tokio::spawn(drain_pipe(stderr_pipe, true, on_output, rx));

    let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(deadline);

    let (outcome, exit_code, err_msg) = tokio::select! {
        status_res = child.wait() => match status_res {
            Ok(status) => (CommandOutcome::Completed, status.code(), None),
            Err(e) => (CommandOutcome::FailedToStart, None, Some(format!("wait failed: {e}"))),
        },
        () = &mut deadline => {
            terminate_tree(&mut child).await;
            (
                CommandOutcome::TimedOut,
                None,
                Some(format!("command timed out after {timeout_ms}ms")),
            )
        }
        () = wait_cancelled(&mut cancel_rx) => {
            terminate_tree(&mut child).await;
            (
                CommandOutcome::Cancelled,
                None,
                Some("command cancelled by caller".to_owned()),
            )
        }
    };

    // A detached grandchild can keep inherited pipe handles open indefinitely.
    exited.send_replace(true);
    let (stdout, stderr) = tokio::join!(stdout_task, stderr_task);
    let stdout = stdout.unwrap_or_default();
    let stderr = stderr.unwrap_or_default();

    RemoteCommandResult {
        request_id: req.request_id,
        target_device,
        transport,
        execution_account: account,
        outcome,
        exit_code,
        stdout,
        stderr,
        duration_ms: started.elapsed().as_millis() as u64,
        denial_reason: None,
        error: err_msg,
    }
}

async fn terminate_tree(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child
        .id()
        .and_then(|id| rustix::process::Pid::from_raw(id.cast_signed()))
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            Command::new("taskkill.exe")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .kill_on_drop(true)
                .output(),
        )
        .await;
    }
    let _ = child.kill().await;
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn drain_pipe<R, F>(
    pipe: Option<R>,
    is_stderr: bool,
    on_output: Arc<F>,
    mut exited: watch::Receiver<bool>,
) -> String
where
    R: tokio::io::AsyncRead + Unpin,
    F: Fn(bool, Vec<u8>) + Send + Sync + 'static,
{
    let Some(mut reader) = pipe else {
        return String::new();
    };
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 4096];
    // A child may have detached after emitting valid JSON. Bound the drain
    // without discarding collected bytes or appending a non-JSON warning.
    let deadline = async {
        let _ = exited.changed().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    tokio::pin!(deadline);
    loop {
        let read = tokio::select! {
            biased;
            () = &mut deadline => break,
            result = reader.read(&mut buf) => result,
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let slice = &buf[..n];
                on_output(is_stderr, slice.to_vec());
                if captured.len() < MAX_CAPTURE_BYTES {
                    let take = (MAX_CAPTURE_BYTES - captured.len()).min(n);
                    captured.extend_from_slice(&slice[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    let mut text = String::from_utf8_lossy(&captured).into_owned();
    if truncated {
        text.push_str("\n...[output truncated at 512 KiB]");
    }
    text
}

fn spawn_denied_command_reply(
    session: PeerSession,
    request_id: u64,
    target_device: String,
    denial_reason: DenialReason,
    error: String,
) {
    tokio::spawn(async move {
        let res = RemoteCommandResult {
            request_id,
            target_device,
            transport: "native_quic".to_owned(),
            execution_account: current_execution_account(),
            outcome: CommandOutcome::Denied,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 0,
            denial_reason: Some(denial_reason),
            error: Some(error),
        };
        let _ = session
            .send_control(&ControlMessage::RemoteCommandDone(Box::new(res)))
            .await;
    });
}

/// Handles an incoming `ControlMessage::RemoteCommandExec` on a [`PeerSession`],
/// enforcing local [`PermissionPolicy::command_exec`] and streaming stdout/stderr + final result.
///
/// When `custom_executor` advertises [`CustomCommandSupport::Available`] (for example, Android
/// built-in Enhanced Mode), execution is delegated to `exec_custom_command`.
#[allow(clippy::too_many_lines)]
pub fn spawn_serve_remote_command<S: std::hash::BuildHasher + Send + 'static>(
    session: PeerSession,
    local_device: DeviceInfo,
    policy: &PermissionPolicy,
    req: RemoteCommandRequest,
    active_cancels: Arc<OrderedMutex<HashMap<u64, watch::Sender<bool>, S>>>,
    custom_executor: Option<Arc<dyn InputInjector>>,
) {
    let request_id = req.request_id;
    let is_mobile = matches!(local_device.platform, Platform::Ios | Platform::Android);
    let shell_support = custom_executor
        .as_ref()
        .map_or(CustomCommandSupport::Default, |exec| {
            exec.custom_command_support()
        });

    match &shell_support {
        CustomCommandSupport::Unavailable(detail) => {
            spawn_denied_command_reply(
                session,
                request_id,
                local_device.id.to_string(),
                DenialReason::OsPermissionMissing,
                detail.clone(),
            );
            return;
        }
        CustomCommandSupport::Default if is_mobile => {
            spawn_denied_command_reply(
                session,
                request_id,
                local_device.id.to_string(),
                DenialReason::PlatformUnsupported,
                "native shell execution is not supported on mobile platforms".to_owned(),
            );
            return;
        }
        CustomCommandSupport::Default | CustomCommandSupport::Available => {}
    }

    if !policy.command_exec {
        spawn_denied_command_reply(
            session,
            request_id,
            local_device.id.to_string(),
            DenialReason::UserDenied,
            "remote command execution is disabled on this device (enable command_exec explicitly)"
                .to_owned(),
        );
        return;
    }

    if shell_support == CustomCommandSupport::Available
        && let Some(executor) = custom_executor
    {
        tokio::spawn(async move {
            let started = Instant::now();
            let req_clone = req;
            let local_id = local_device.id.to_string();
            let res = match tokio::task::spawn_blocking(move || {
                executor.exec_custom_command(&req_clone)
            })
            .await
            {
                Ok(Ok(mut r)) => {
                    r.request_id = request_id;
                    if r.target_device.is_empty() {
                        r.target_device = local_id;
                    }
                    r
                }
                Ok(Err(e)) => RemoteCommandResult {
                    request_id,
                    target_device: local_id,
                    transport: "native_quic_android_daemon".to_owned(),
                    execution_account: "shell".to_owned(),
                    outcome: CommandOutcome::FailedToStart,
                    exit_code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    denial_reason: None,
                    error: Some(e.to_string()),
                },
                Err(e) => RemoteCommandResult {
                    request_id,
                    target_device: local_id,
                    transport: "native_quic_android_daemon".to_owned(),
                    execution_account: "shell".to_owned(),
                    outcome: CommandOutcome::FailedToStart,
                    exit_code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    denial_reason: None,
                    error: Some(format!("custom command task panicked: {e}")),
                },
            };
            let _ = session
                .send_control(&ControlMessage::RemoteCommandDone(Box::new(res)))
                .await;
        });
        return;
    }

    let (cancel_tx, cancel_rx) = watch::channel(false);
    if let Ok(mut guard) = active_cancels.lock() {
        guard.insert(request_id, cancel_tx);
    }

    tokio::spawn(async move {
        let stream_session = session.clone();
        let on_output = Arc::new(move |is_stderr: bool, chunk: Vec<u8>| {
            let s = stream_session.clone();
            tokio::spawn(async move {
                let _ = s
                    .send_control(&ControlMessage::RemoteCommandOutput {
                        request_id,
                        is_stderr,
                        chunk,
                    })
                    .await;
            });
        });

        let result = execute_local_command(
            req,
            local_device.id.to_string(),
            "native_quic".to_owned(),
            cancel_rx,
            on_output,
        )
        .await;

        if let Ok(mut guard) = active_cancels.lock() {
            guard.remove(&request_id);
        }

        let _ = session
            .send_control(&ControlMessage::RemoteCommandDone(Box::new(result)))
            .await;
    });
}

/// Evaluates an incoming `ControlMessage::FileWritePrepare` against local policy, path bounds,
/// and overwrite rules, returning the [`FileOpResponse`] ready/denial reply.
pub async fn evaluate_file_write_prepare(
    policy: &PermissionPolicy,
    inbox_dir: &Path,
    req: &FileWritePrepareRequest,
) -> FileOpResponse {
    if !policy.file_write {
        return FileOpResponse {
            request_id: req.request_id,
            ok: false,
            path: req.path.clone(),
            bytes_len: 0,
            blake3_hex: None,
            denial_reason: Some(DenialReason::UserDenied),
            error: Some(
                "remote file write is disabled on this device (enable file_write explicitly)"
                    .to_owned(),
            ),
        };
    }

    let validated = match validate_authorized_path(&req.path, &policy.allowed_file_roots, inbox_dir)
    {
        Ok(p) => p,
        Err((reason, err)) => {
            return FileOpResponse {
                request_id: req.request_id,
                ok: false,
                path: req.path.clone(),
                bytes_len: 0,
                blake3_hex: None,
                denial_reason: Some(reason),
                error: Some(err),
            };
        }
    };

    if req.overwrite == OverwritePolicy::FailIfExists
        && tokio::fs::try_exists(&validated).await.unwrap_or(false)
    {
        return FileOpResponse {
            request_id: req.request_id,
            ok: false,
            path: validated.display().to_string(),
            bytes_len: 0,
            blake3_hex: None,
            denial_reason: Some(DenialReason::UserDenied),
            error: Some(format!(
                "destination `{}` already exists (overwrite policy is fail_if_exists)",
                validated.display()
            )),
        };
    }

    FileOpResponse {
        request_id: req.request_id,
        ok: true,
        path: validated.display().to_string(),
        bytes_len: req.total_bytes,
        blake3_hex: None,
        denial_reason: None,
        error: None,
    }
}

/// Validates and streams an authorized local file back to the requesting peer over Lane-3 Bulk,
/// or replies with a structured denial/error [`ControlMessage::FileOpResp`].
pub fn spawn_serve_file_read(
    session: PeerSession,
    policy: PermissionPolicy,
    inbox_dir: PathBuf,
    req: FileReadRequest,
    bulk_bytes_tx: Option<Arc<AtomicU64>>,
) {
    tokio::spawn(async move {
        if !policy.file_read {
            let _ = session
                .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                    request_id: req.request_id,
                    ok: false,
                    path: req.path,
                    bytes_len: 0,
                    blake3_hex: None,
                    denial_reason: Some(DenialReason::UserDenied),
                    error: Some(
                        "remote file read is disabled on this device (enable file_read explicitly)"
                            .to_owned(),
                    ),
                })))
                .await;
            return;
        }

        let validated =
            match validate_authorized_path(&req.path, &policy.allowed_file_roots, &inbox_dir) {
                Ok(p) => p,
                Err((reason, err)) => {
                    let _ = session
                        .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                            request_id: req.request_id,
                            ok: false,
                            path: req.path,
                            bytes_len: 0,
                            blake3_hex: None,
                            denial_reason: Some(reason),
                            error: Some(err),
                        })))
                        .await;
                    return;
                }
            };

        match tokio::fs::metadata(&validated).await {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                let _ = session
                    .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                        request_id: req.request_id,
                        ok: false,
                        path: validated.display().to_string(),
                        bytes_len: 0,
                        blake3_hex: None,
                        denial_reason: Some(DenialReason::PathOutOfBounds),
                        error: Some("requested path is not a regular file".to_owned()),
                    })))
                    .await;
                return;
            }
            Err(e) => {
                let _ = session
                    .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                        request_id: req.request_id,
                        ok: false,
                        path: validated.display().to_string(),
                        bytes_len: 0,
                        blake3_hex: None,
                        denial_reason: None,
                        error: Some(format!("cannot open requested file: {e}")),
                    })))
                    .await;
                return;
            }
        }

        match session
            .send_direct_file_bulk(
                req.request_id,
                validated.display().to_string(),
                true,
                true,
                &validated,
            )
            .await
        {
            Ok(summary) => {
                if let Some(counter) = bulk_bytes_tx {
                    counter.fetch_add(summary.bytes_transferred, Ordering::Relaxed);
                }
            }
            Err(e) => {
                let _ = session
                    .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                        request_id: req.request_id,
                        ok: false,
                        path: validated.display().to_string(),
                        bytes_len: 0,
                        blake3_hex: None,
                        denial_reason: None,
                        error: Some(format!("bulk send failed: {e}")),
                    })))
                    .await;
            }
        }
    });
}

/// Validates and atomically commits an incoming Lane-3 `DirectFile` push, sending the final
/// [`ControlMessage::FileOpResp`] back to the pushing peer.
#[allow(clippy::too_many_arguments)]
pub fn spawn_commit_incoming_file_push(
    session: PeerSession,
    policy: PermissionPolicy,
    inbox_dir: PathBuf,
    request_id: u64,
    target_path: String,
    overwrite: bool,
    staged_path: PathBuf,
    bytes_transferred: u64,
    blake3_hex: String,
) {
    tokio::spawn(async move {
        let ov = if overwrite {
            OverwritePolicy::Overwrite
        } else {
            OverwritePolicy::FailIfExists
        };
        if !policy.file_write {
            let _ = tokio::fs::remove_file(&staged_path).await;
            let _ = session
                .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                    request_id,
                    ok: false,
                    path: target_path,
                    bytes_len: 0,
                    blake3_hex: None,
                    denial_reason: Some(DenialReason::UserDenied),
                    error: Some("remote file write is disabled on this device".to_owned()),
                })))
                .await;
            return;
        }

        let validated =
            match validate_authorized_path(&target_path, &policy.allowed_file_roots, &inbox_dir) {
                Ok(p) => p,
                Err((reason, err)) => {
                    let _ = tokio::fs::remove_file(&staged_path).await;
                    let _ = session
                        .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                            request_id,
                            ok: false,
                            path: target_path,
                            bytes_len: 0,
                            blake3_hex: None,
                            denial_reason: Some(reason),
                            error: Some(err),
                        })))
                        .await;
                    return;
                }
            };

        match commit_staged_file(&staged_path, &validated, ov).await {
            Ok(()) => {
                let _ = session
                    .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                        request_id,
                        ok: true,
                        path: validated.display().to_string(),
                        bytes_len: bytes_transferred,
                        blake3_hex: Some(blake3_hex),
                        denial_reason: None,
                        error: None,
                    })))
                    .await;
            }
            Err((reason, err)) => {
                let _ = session
                    .send_control(&ControlMessage::FileOpResp(Box::new(FileOpResponse {
                        request_id,
                        ok: false,
                        path: validated.display().to_string(),
                        bytes_len: 0,
                        blake3_hex: None,
                        denial_reason: Some(reason),
                        error: Some(err),
                    })))
                    .await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn committing_a_file_follows_the_overwrite_policy() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join("staged");
        let dest = dir.path().join("new-folder").join("report");

        std::fs::write(&staged, "first").unwrap();
        commit_staged_file(&staged, &dest, OverwritePolicy::FailIfExists)
            .await
            .unwrap();

        std::fs::write(&staged, "second").unwrap();
        let (reason, _) = commit_staged_file(&staged, &dest, OverwritePolicy::FailIfExists)
            .await
            .unwrap_err();
        assert_eq!(reason, DenialReason::UserDenied);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "first");
        assert!(!staged.exists());

        std::fs::write(&staged, "third").unwrap();
        commit_staged_file(&staged, &dest, OverwritePolicy::Overwrite)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "third");
    }

    #[tokio::test]
    async fn detached_child_does_not_erase_parent_output() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, reader) = tokio::io::duplex(64);
        let (tx, rx) = watch::channel(false);
        writer.write_all("跨机".as_bytes()).await.unwrap();
        tx.send_replace(true);
        let result = drain_pipe(Some(reader), false, Arc::new(|_, _| {}), rx).await;
        assert_eq!(result, "跨机");
        drop(writer);
    }

    #[tokio::test]
    async fn local_command_separates_stdout_stderr_and_exit_code() {
        let (_tx, rx) = watch::channel(false);
        let command = if cfg!(windows) {
            "Write-Output hello-out; [Console]::Error.WriteLine('hello-err'); exit 3"
        } else {
            "echo hello-out && echo hello-err >&2 && exit 3"
        };
        let req = RemoteCommandRequest {
            request_id: 7,
            command: command.to_owned(),
            args: Vec::new(),
            cwd: None,
            // A first PowerShell start on a busy machine can take many seconds.
            timeout_ms: 60_000,
            use_shell: true,
        };
        let res = execute_local_command(
            req,
            "local".to_owned(),
            "local".to_owned(),
            rx,
            Arc::new(|_, _| {}),
        )
        .await;
        assert_eq!(res.outcome, CommandOutcome::Completed);
        assert_eq!(res.exit_code, Some(3));
        assert!(res.stdout.contains("hello-out"));
        assert!(res.stderr.contains("hello-err"));
    }

    #[tokio::test]
    async fn local_command_honors_cancel_and_timeout() {
        let (tx, rx) = watch::channel(false);
        let req = RemoteCommandRequest {
            request_id: 8,
            command: "sleep 10".to_owned(),
            args: Vec::new(),
            cwd: None,
            timeout_ms: 10_000,
            use_shell: true,
        };
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = tx.send(true);
        });
        let res = execute_local_command(
            req,
            "local".to_owned(),
            "local".to_owned(),
            rx,
            Arc::new(|_, _| {}),
        )
        .await;
        assert_eq!(res.outcome, CommandOutcome::Cancelled);
    }

    #[test]
    fn authorized_path_blocks_traversal_and_escape() {
        let root = std::env::temp_dir().join(format!(
            "unbezel-root-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).unwrap();
        let roots = vec![root.display().to_string()];

        assert!(validate_authorized_path("logs/app.log", &roots, &root).is_ok());
        let err_parent = validate_authorized_path("../escape.txt", &roots, &root).unwrap_err();
        assert_eq!(err_parent.0, DenialReason::PathOutOfBounds);
        let err_abs = validate_authorized_path("/etc/passwd", &roots, &root).unwrap_err();
        assert_eq!(err_abs.0, DenialReason::PathOutOfBounds);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn android_enhanced_mode_controls_command_exec_capability() {
        let android = DeviceInfo::new(
            unbezel_proto::DeviceId::new("android-pixel"),
            "Pixel",
            Platform::Android,
            unbezel_proto::DeviceRole::Control,
            unbezel_proto::DisplaySpec::from_diagonal_inches(1080, 2400, 6.4, 3.0),
            unbezel_proto::DeviceCapabilities::desktop_full(),
        );
        let ios = DeviceInfo::new(
            unbezel_proto::DeviceId::new("ios-iphone"),
            "iPhone",
            Platform::Ios,
            unbezel_proto::DeviceRole::Pocket,
            unbezel_proto::DisplaySpec::from_diagonal_inches(1179, 2556, 6.1, 3.0),
            unbezel_proto::DeviceCapabilities::mobile_pocket(),
        );
        let enabled_policy = PermissionPolicy {
            command_exec: true,
            ..PermissionPolicy::default()
        };

        // Android Default Mode (Enhanced daemon inactive): OsPermissionMissing even if command_exec toggled.
        let default_report = build_local_capability_report_with_shell(
            &android,
            "fp",
            &enabled_policy,
            &CustomCommandSupport::Unavailable("enhanced daemon inactive".to_owned()),
        );
        let default_cmd = default_report
            .capabilities
            .iter()
            .find(|c| c.capability == CapabilityKind::CommandExec)
            .unwrap();
        assert!(!default_cmd.available);
        assert_eq!(default_cmd.reason, Some(DenialReason::OsPermissionMissing));

        // Android Enhanced Mode ready, but command_exec opt-in switch is OFF -> UserDenied.
        let denied_report = build_local_capability_report_with_shell(
            &android,
            "fp",
            &PermissionPolicy::default(),
            &CustomCommandSupport::Available,
        );
        let denied_cmd = denied_report
            .capabilities
            .iter()
            .find(|c| c.capability == CapabilityKind::CommandExec)
            .unwrap();
        assert!(!denied_cmd.available);
        assert_eq!(denied_cmd.reason, Some(DenialReason::UserDenied));

        // Android Enhanced Mode ready + command_exec opt-in switch ON -> Available.
        let enhanced_report = build_local_capability_report_with_shell(
            &android,
            "fp",
            &enabled_policy,
            &CustomCommandSupport::Available,
        );
        let enhanced_cmd = enhanced_report
            .capabilities
            .iter()
            .find(|c| c.capability == CapabilityKind::CommandExec)
            .unwrap();
        assert!(enhanced_cmd.available);
        assert_eq!(enhanced_cmd.reason, None);

        // iOS stays PlatformUnsupported.
        let ios_report = build_local_capability_report_with_shell(
            &ios,
            "fp",
            &enabled_policy,
            &CustomCommandSupport::Default,
        );
        let ios_cmd = ios_report
            .capabilities
            .iter()
            .find(|c| c.capability == CapabilityKind::CommandExec)
            .unwrap();
        assert!(!ios_cmd.available);
        assert_eq!(ios_cmd.reason, Some(DenialReason::PlatformUnsupported));
    }
}
