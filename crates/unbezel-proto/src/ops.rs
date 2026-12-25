//! P0 + P1 cross-device capability policy, caller identity, audit records, remote command
//! execution, and authorized bidirectional file transfer protocol types.

use serde::{Deserialize, Serialize};

use crate::device::{DeviceId, Platform};

/// Fine-grained operational capability category exposed by a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKind {
    Screenshot,
    Input,
    Clipboard,
    FileRead,
    FileWrite,
    CommandExec,
}

/// Structured, machine-readable denial or unavailability reason shared across GUI, CLI, and MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenialReason {
    PlatformUnsupported,
    OsPermissionMissing,
    UserDenied,
    CallerRevoked,
    DeviceOffline,
    PathOutOfBounds,
    TargetAmbiguous,
    IdentityChanged,
    /// The user has to confirm in the desktop app first. Only used on this device: peers running
    /// an older version cannot decode it.
    ApprovalRequired,
}

impl DenialReason {
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::PlatformUnsupported => "platform_unsupported",
            Self::OsPermissionMissing => "os_permission_missing",
            Self::UserDenied => "user_denied",
            Self::CallerRevoked => "caller_revoked",
            Self::DeviceOffline => "device_offline",
            Self::PathOutOfBounds => "path_out_of_bounds",
            Self::TargetAmbiguous => "target_ambiguous",
            Self::IdentityChanged => "identity_changed",
            Self::ApprovalRequired => "approval_required",
        }
    }
}

/// Availability and denial explanation for a single [`CapabilityKind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityStatus {
    pub capability: CapabilityKind,
    pub available: bool,
    pub reason: Option<DenialReason>,
    pub detail: Option<String>,
}

/// Fine-grained local permission policy for remote/script/AI access.
///
/// Per P0 security defaults, newly joined devices keep `command_exec` and `file_write`
/// disabled until explicitly enabled by the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionPolicy {
    pub screenshot: bool,
    pub input: bool,
    pub clipboard: bool,
    pub file_read: bool,
    pub file_write: bool,
    pub command_exec: bool,
    /// Explicit directory roots permitted for bidirectional file read/write.
    /// Empty list falls back to the local Shelf inbox directory only.
    pub allowed_file_roots: Vec<String>,
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        Self {
            screenshot: false,
            input: false,
            clipboard: true,
            file_read: false,
            file_write: false,
            command_exec: false,
            allowed_file_roots: Vec::new(),
        }
    }
}

impl PermissionPolicy {
    /// Convenience constructor matching legacy `--allow-agent` (enables `screenshot`, `input`,
    /// `clipboard`, and `file_read`, while keeping `command_exec` and `file_write` explicit).
    pub fn from_allow_agent(allow_agent: bool) -> Self {
        Self {
            screenshot: allow_agent,
            input: allow_agent,
            clipboard: true,
            file_read: allow_agent,
            file_write: false,
            command_exec: false,
            allowed_file_roots: Vec::new(),
        }
    }

    pub const fn allows(&self, kind: CapabilityKind) -> bool {
        match kind {
            CapabilityKind::Screenshot => self.screenshot,
            CapabilityKind::Input => self.input,
            CapabilityKind::Clipboard => self.clipboard,
            CapabilityKind::FileRead => self.file_read,
            CapabilityKind::FileWrite => self.file_write,
            CapabilityKind::CommandExec => self.command_exec,
        }
    }

    /// Whether this policy opens anything that `current` keeps closed.
    pub fn grants_beyond(&self, current: &Self) -> bool {
        let opens = [
            CapabilityKind::Screenshot,
            CapabilityKind::Input,
            CapabilityKind::Clipboard,
            CapabilityKind::FileRead,
            CapabilityKind::FileWrite,
            CapabilityKind::CommandExec,
        ]
        .into_iter()
        .any(|kind| self.allows(kind) && !current.allows(kind));
        // An empty list stands for the default folder, so it is a grant of its own.
        let widens_roots = if self.allowed_file_roots.is_empty() {
            !current.allowed_file_roots.is_empty()
        } else {
            self.allowed_file_roots
                .iter()
                .any(|root| !current.allowed_file_roots.contains(root))
        };
        opens || widens_roots
    }
}

/// Runtime capability & trust inspection report for a local or remote device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCapabilityReport {
    pub device_id: DeviceId,
    pub platform: Platform,
    pub fingerprint: String,
    pub trusted: bool,
    pub identity_changed: bool,
    pub policy: PermissionPolicy,
    pub capabilities: Vec<CapabilityStatus>,
}

/// Category of caller invoking a local or remote operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerKind {
    HumanUi,
    Cli,
    McpClient,
    RemotePeer,
}

/// Identifies which human UI, script, or AI MCP client requested an operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerIdentity {
    pub caller_id: String,
    pub kind: CallerKind,
    pub label: Option<String>,
}

impl Default for CallerIdentity {
    fn default() -> Self {
        Self {
            caller_id: "cli".to_owned(),
            kind: CallerKind::Cli,
            label: None,
        }
    }
}

/// Privacy-safe audit entry recording who invoked what operation on which target and the outcome.
///
/// By design, command bodies, credentials, screenshots, and clipboard text are never recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityRecord {
    pub id: u64,
    pub timestamp_ms: u64,
    pub caller_id: String,
    pub caller_kind: CallerKind,
    /// The device the request came from. `None` when it was made on this device.
    #[serde(default)]
    pub source_device: Option<String>,
    pub target_device: String,
    pub operation: String,
    pub execution_account: Option<String>,
    pub transport: String,
    pub ok: bool,
    pub denial_reason: Option<DenialReason>,
    pub summary: String,
    /// How many times in a row this happened, for steps that repeat quickly such as screenshots.
    #[serde(default = "one")]
    pub count: u32,
}

const fn one() -> u32 {
    1
}

/// Request to execute a single command on a remote peer (native QUIC shell or SSH).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCommandRequest {
    pub request_id: u64,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub timeout_ms: u64,
    /// When true, runs `command` via the target OS shell (`sh -c` on Unix, `powershell -NoProfile -Command` on Windows).
    pub use_shell: bool,
}

/// Final lifecycle outcome of a remote command execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutcome {
    Completed,
    TimedOut,
    Cancelled,
    Denied,
    FailedToStart,
    DisconnectedUnknown,
}

/// Structured command execution result separating stdout, stderr, exit code, and outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCommandResult {
    pub request_id: u64,
    pub target_device: String,
    pub transport: String,
    pub execution_account: String,
    pub outcome: CommandOutcome,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub denial_reason: Option<DenialReason>,
    pub error: Option<String>,
}

/// Explicit overwrite strategy for authorized bidirectional file operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverwritePolicy {
    #[default]
    FailIfExists,
    Overwrite,
}

/// Request asking a remote peer to validate and stream a file back over Lane-3 Bulk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileReadRequest {
    pub request_id: u64,
    pub path: String,
}

/// Pre-flight request asking a remote peer to authorize a file write before Lane-3 Bulk streaming.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWritePrepareRequest {
    pub request_id: u64,
    pub path: String,
    pub overwrite: OverwritePolicy,
    pub total_bytes: u64,
}

/// Reply for file pre-flight validation, file push completion, or file read denial/error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOpResponse {
    pub request_id: u64,
    pub ok: bool,
    pub path: String,
    pub bytes_len: u64,
    pub blake3_hex: Option<String>,
    pub denial_reason: Option<DenialReason>,
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_policy_that_opens_something_counts_as_a_grant() {
        let none = PermissionPolicy::default();
        let shell = PermissionPolicy { command_exec: true, ..none.clone() };
        assert!(shell.grants_beyond(&none));
        assert!(!none.grants_beyond(&shell));
        assert!(!shell.grants_beyond(&shell));
        // Closing one thing does not excuse opening another.
        let swap = PermissionPolicy { input: true, ..none.clone() };
        assert!(swap.grants_beyond(&shell));

        let roots = |list: &[&str]| PermissionPolicy {
            allowed_file_roots: list.iter().map(ToString::to_string).collect(),
            ..none.clone()
        };
        assert!(roots(&["/a", "/b"]).grants_beyond(&roots(&["/a"])));
        assert!(!roots(&["/a"]).grants_beyond(&roots(&["/a", "/b"])));
        assert!(roots(&[]).grants_beyond(&roots(&["/a"])));
        assert!(roots(&["/a"]).grants_beyond(&roots(&[])));
    }
}
