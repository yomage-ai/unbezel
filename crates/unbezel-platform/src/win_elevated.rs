//! Windows Option-1 elevated input helper (`--elevated-input-helper`) over a per-user,
//! mutually authenticated Named Pipe + per-SID on-demand `RunLevel=HighestAvailable` Scheduled Task.
//!
//! Security architecture:
//! - The desktop GUI (`unbezel-app.exe`) stays at Medium Integrity Level (preserving Windows Explorer
//!   OLE drag-and-drop and Per-User silent self-updates).
//! - During one-time UAC setup (`--setup-elevated-helper`), the elevated process copies itself into
//!   an Administrator-only directory (`<SystemDrive>\ProgramData\Unbezel\elevated\unbezel-helper.exe`)
//!   with owner/group set to `BUILTIN\Administrators` and an explicit protected DACL
//!   `O:BAG:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)` on both parent and child directories, and records
//!   the authorized `unbezel-app.exe` canonical path in an Admin-only install record.
//! - A per-SID on-demand Scheduled Task (`RunLevel=HighestAvailable`) points exclusively at that
//!   Admin-protected binary and is registered in memory (no temp XML files) via Task Scheduler 2.0
//!   COM with explicit SDDL `D:(A;;FA;;;BA)(A;;FA;;;SY)(A;;GRGX;;;{user_sid})`.
//! - Before transmitting the single-use CSPRNG nonce or any input command, the Medium-IL client
//!   authenticates the connected pipe server via `GetNamedPipeServerProcessId` +
//!   `QueryFullProcessImageNameW == <SystemDrive>\ProgramData\Unbezel\elevated\unbezel-helper.exe`,
//!   and the server verifies the client matches the Admin-recorded canonical `unbezel-app.exe` path
//!   and exchanges helper version metadata so stale protected copies are detected across app updates.
//! - All pipe I/O uses `FILE_FLAG_OVERLAPPED` with strict deadlines (`CancelIoEx`), a dedicated
//!   non-blocking client worker thread, and graceful parent-exit watchdog cleanup that always
//!   releases held synthetic keys and mouse buttons before exiting.

#![allow(unsafe_code, clippy::cast_possible_wrap)]

use serde::{Deserialize, Serialize};

/// Prefix for per-SID Task Scheduler task names registered once via UAC.
pub const ELEVATED_TASK_PREFIX: &str = "UnbezelElevatedInputHelper";

/// Magic header for the binary Named Pipe handshake (`UBEL` + protocol version `3`).
pub const HANDSHAKE_MAGIC: [u8; 4] = *b"UBEL";
pub const HANDSHAKE_VERSION: u8 = 3;
pub const HANDSHAKE_NONCE_LEN: usize = 32;
pub const HANDSHAKE_ACK_OK: u8 = 0x01;
pub const PING_ACK_BYTE: u8 = 0xAA;

/// Maximum UTF-16 code units accepted in a single `TypeUnicode` helper command.
pub const MAX_TYPE_UTF16_UNITS: usize = 4096;
/// Safe default chunk size (in UTF-16 code units) for splitting arbitrary text on `char` boundaries.
pub const DEFAULT_TYPE_CHUNK_UTF16_UNITS: usize = 2048;
/// Maximum queued commands in the non-blocking elevated client before detaching a stalled helper.
pub const MAX_CLIENT_QUEUE_LEN: usize = 256;
/// Maximum single-axis displacement (pixels) for coalesced `MoveDelta` commands in the elevated
/// queue, matching the receiver cap so Windows pointer acceleration curves stay undistorted.
pub const MAX_COALESCED_DELTA_PX: i32 = 128;

/// SDDL protecting `<SystemDrive>\ProgramData\Unbezel` and its `elevated` subtree:
/// Owner = `BUILTIN\Administrators` (`BA`), Group = `BUILTIN\Administrators` (`BA`),
/// Protected DACL granting ONLY Administrators (`BA`) and SYSTEM (`SY`) full control.
pub const PROTECTED_HELPER_DIR_SDDL: &str = "O:BAG:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)";

/// Live status of Windows elevated input support exposed to the desktop UI and diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowsElevatedInputStatus {
    /// True on Windows desktops; false on macOS/Linux/mobile.
    pub supported: bool,
    /// True when the current `unbezel-app.exe` process itself already runs at High IL (Admin).
    pub process_elevated: bool,
    /// True when the current user's per-SID elevated helper scheduled task is registered.
    pub task_installed: bool,
    /// True when the Named Pipe connection to the High-IL helper is currently active.
    pub helper_connected: bool,
    /// True when the Admin-protected helper binary copy is older/incompatible with the current app
    /// version and requires a one-click elevated repair/upgrade.
    pub helper_outdated: bool,
    /// Cumulative count of local Medium-IL `SendInput` calls returning `0` (possible UIPI block).
    pub uipi_blocked_count: u64,
    /// Cumulative count of High-IL helper `SendInput` calls that returned fewer events than requested
    /// (e.g. Secure Desktop / UAC prompt).
    pub helper_failed_count: u64,
}

/// Whitelisted input-only commands accepted by `--elevated-input-helper`.
///
/// By design this protocol exposes ZERO command execution, file access, or arbitrary
/// window-message APIs — strictly mouse/keyboard `SendInput` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevatedCommand {
    MoveDelta { dx: i32, dy: i32 },
    WarpAbsolute { norm_x: i32, norm_y: i32 },
    Scroll { dx_wheel: i32, dy_wheel: i32 },
    Key { vk: u16, extended: bool, key_up: bool },
    MouseButton { button_code: u8, button_up: bool },
    TypeUnicode { utf16_units: Vec<u16> },
    ReleaseAll,
    Ping,
    Shutdown,
    /// Triggers the Windows Secure Attention Sequence (`Ctrl+Alt+Del`) via `sas.dll!SendSAS`.
    SendSas,
}

/// Splits arbitrary UTF-8 text into UTF-16 unit chunks each `<= max_units` without ever splitting a
/// UTF-16 surrogate pair (splits strictly on Unicode scalar `char` boundaries).
pub fn split_utf16_chunks(text: &str, max_units: usize) -> Vec<Vec<u16>> {
    let cap = max_units.max(2);
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut unit_buf = [0u16; 2];

    for ch in text.chars() {
        let encoded = ch.encode_utf16(&mut unit_buf);
        if !current.is_empty() && current.len() + encoded.len() > cap {
            chunks.push(std::mem::take(&mut current));
        }
        current.extend_from_slice(encoded);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Validates a canonical Windows SID string (e.g. `S-1-5-21-...`) before embedding into SDDL,
/// task XML, or task/pipe names.
pub fn is_valid_windows_sid(sid: &str) -> bool {
    let mut parts = sid.split('-');
    if parts.next() != Some("S") || parts.next() != Some("1") {
        return false;
    }
    let Some(authority) = parts.next() else {
        return false;
    };
    if authority.is_empty() || !authority.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut sub_count = 0usize;
    for sub in parts {
        if sub.is_empty() || sub.len() > 10 || !sub.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if sub.parse::<u32>().is_err() {
            return false;
        }
        sub_count += 1;
    }
    sub_count >= 1 && sid.len() <= 184
}

fn fnv1a_64(input: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in input {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Builds a per-SID Scheduled Task name so multiple Windows accounts on the same machine never
/// overwrite each other's tasks.
pub fn task_name_for_sid(user_sid: &str) -> String {
    let hash = fnv1a_64(user_sid.as_bytes());
    format!("{ELEVATED_TASK_PREFIX}-{hash:016x}")
}

/// Builds the deterministic per-user Named Pipe name scoped to the user's SID hash.
pub fn pipe_name_for_sid(user_sid: &str) -> String {
    let hash = fnv1a_64(user_sid.as_bytes());
    format!(r"\\.\pipe\unbezel-elevated-input-{hash:016x}")
}

/// Builds the SDDL string allowing ONLY `user_sid` read/write access to the Named Pipe while
/// lowering its Mandatory Integrity Label to Medium (`ME`, No-Write-Up) so the non-elevated
/// `unbezel-app.exe` (same SID, Medium IL) can open the High-IL server pipe without MIC
/// `ERROR_ACCESS_DENIED`, while Low-IL / `AppContainer` sandboxes remain blocked from writing.
pub fn pipe_sddl_for_sid(user_sid: &str) -> String {
    format!("D:(A;;GRGW;;;{user_sid})S:(ML;;NW;;;ME)")
}

/// Builds the Task Scheduler SDDL granting Administrators/SYSTEM full control and ONLY
/// `user_sid` Read+Execute (`GRGX`) so non-elevated `unbezel-app.exe` can trigger the task
/// without UAC while remaining unable to alter its command line.
pub fn task_sddl_for_sid(user_sid: &str) -> String {
    format!("D:(A;;FA;;;BA)(A;;FA;;;SY)(A;;GRGX;;;{user_sid})")
}

/// Encodes an [`ElevatedCommand`] into a compact binary frame suitable for local Named Pipe I/O.
///
/// Explicitly returns `Err` instead of silently truncating if a single `TypeUnicode` command
/// exceeds [`MAX_TYPE_UTF16_UNITS`].
pub fn encode_command(cmd: &ElevatedCommand, out: &mut Vec<u8>) -> Result<(), String> {
    out.clear();
    match cmd {
        ElevatedCommand::MoveDelta { dx, dy } => {
            out.push(1);
            out.extend_from_slice(&dx.to_le_bytes());
            out.extend_from_slice(&dy.to_le_bytes());
        }
        ElevatedCommand::WarpAbsolute { norm_x, norm_y } => {
            out.push(2);
            out.extend_from_slice(&norm_x.to_le_bytes());
            out.extend_from_slice(&norm_y.to_le_bytes());
        }
        ElevatedCommand::Scroll { dx_wheel, dy_wheel } => {
            out.push(3);
            out.extend_from_slice(&dx_wheel.to_le_bytes());
            out.extend_from_slice(&dy_wheel.to_le_bytes());
        }
        ElevatedCommand::Key {
            vk,
            extended,
            key_up,
        } => {
            out.push(4);
            out.extend_from_slice(&vk.to_le_bytes());
            out.push(u8::from(*extended));
            out.push(u8::from(*key_up));
        }
        ElevatedCommand::MouseButton {
            button_code,
            button_up,
        } => {
            out.push(5);
            out.push(*button_code);
            out.push(u8::from(*button_up));
        }
        ElevatedCommand::TypeUnicode { utf16_units } => {
            if utf16_units.len() > MAX_TYPE_UTF16_UNITS {
                return Err(format!(
                    "TypeUnicode payload ({} UTF-16 units) exceeds max frame cap ({MAX_TYPE_UTF16_UNITS}); chunk input first",
                    utf16_units.len()
                ));
            }
            out.push(6);
            out.extend_from_slice(&(utf16_units.len() as u32).to_le_bytes());
            for &unit in utf16_units {
                out.extend_from_slice(&unit.to_le_bytes());
            }
        }
        ElevatedCommand::ReleaseAll => out.push(7),
        ElevatedCommand::Ping => out.push(8),
        ElevatedCommand::Shutdown => out.push(9),
        ElevatedCommand::SendSas => out.push(10),
    }
    Ok(())
}

/// Reads and decodes a single [`ElevatedCommand`] from a byte reader.
pub fn read_command<R: std::io::Read>(reader: &mut R) -> std::io::Result<ElevatedCommand> {
    let mut tag = [0u8; 1];
    reader.read_exact(&mut tag)?;
    match tag[0] {
        1 => {
            let mut buf = [0u8; 8];
            reader.read_exact(&mut buf)?;
            Ok(ElevatedCommand::MoveDelta {
                dx: i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
                dy: i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            })
        }
        2 => {
            let mut buf = [0u8; 8];
            reader.read_exact(&mut buf)?;
            Ok(ElevatedCommand::WarpAbsolute {
                norm_x: i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
                norm_y: i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            })
        }
        3 => {
            let mut buf = [0u8; 8];
            reader.read_exact(&mut buf)?;
            Ok(ElevatedCommand::Scroll {
                dx_wheel: i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
                dy_wheel: i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            })
        }
        4 => {
            let mut buf = [0u8; 4];
            reader.read_exact(&mut buf)?;
            Ok(ElevatedCommand::Key {
                vk: u16::from_le_bytes([buf[0], buf[1]]),
                extended: buf[2] != 0,
                key_up: buf[3] != 0,
            })
        }
        5 => {
            let mut buf = [0u8; 2];
            reader.read_exact(&mut buf)?;
            Ok(ElevatedCommand::MouseButton {
                button_code: buf[0],
                button_up: buf[1] != 0,
            })
        }
        6 => {
            let mut len_buf = [0u8; 4];
            reader.read_exact(&mut len_buf)?;
            let count = u32::from_le_bytes(len_buf) as usize;
            if count > MAX_TYPE_UTF16_UNITS {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "TypeUnicode payload exceeds cap",
                ));
            }
            let mut raw = vec![0u8; count * 2];
            reader.read_exact(&mut raw)?;
            let mut units = Vec::with_capacity(count);
            for chunk in raw.as_chunks::<2>().0 {
                units.push(u16::from_le_bytes(*chunk));
            }
            Ok(ElevatedCommand::TypeUnicode { utf16_units: units })
        }
        7 => Ok(ElevatedCommand::ReleaseAll),
        8 => Ok(ElevatedCommand::Ping),
        9 => Ok(ElevatedCommand::Shutdown),
        10 => Ok(ElevatedCommand::SendSas),
        other => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unknown elevated command tag {other}"),
        )),
    }
}

/// Escapes special XML characters for safe embedding into Task Scheduler XML definitions.
pub fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Builds a Task Scheduler 2.0 XML definition for the on-demand High-IL input helper.
pub fn build_scheduled_task_xml(user_sid: &str, exe_path: &str) -> String {
    let sid = xml_escape(user_sid);
    let exe = xml_escape(exe_path);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Author>Unbezel</Author>
    <Description>On-demand elevated input injection helper for Unbezel (allows remote pointer/keyboard input into Task Manager and Administrator windows without elevating the GUI).</Description>
  </RegistrationInfo>
  <Triggers />
  <Principals>
    <Principal id="Author">
      <UserId>{sid}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>--elevated-input-helper</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

/// Standard RFC 4648 Base64 encoder (used for PowerShell `-EncodedCommand` and in-memory XML
/// transport without adding crate dependencies or touching Win32 console handles).
#[cfg(any(target_os = "windows", test))]
pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Encodes a PowerShell script string as UTF-16LE Base64 for `powershell.exe -EncodedCommand`.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn encode_powershell_utf16le_base64(script: &str) -> String {
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    encode_base64(&bytes)
}

#[cfg(target_os = "windows")]
mod imp {
    use std::{
        ffi::OsString,
        fs::OpenOptions,
        io::{self, Read, Write},
        os::windows::{
            ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle, process::CommandExt,
        },
        path::{Path, PathBuf},
        process::Command,
        ptr,
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use serde::{Deserialize, Serialize};
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_CANCELLED, ERROR_INVALID_PARAMETER, ERROR_IO_PENDING,
            ERROR_PIPE_CONNECTED, FreeLibrary, GENERIC_READ, GENERIC_WRITE, HANDLE,
            INVALID_HANDLE_VALUE, LUID, LocalFree, WAIT_OBJECT_0,
        },
        Security::{
            ACL, AdjustTokenPrivileges, Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
            },
            Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
            DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, GetSecurityDescriptorDacl,
            GetSecurityDescriptorGroup, GetSecurityDescriptorOwner, GetTokenInformation,
            LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, OWNER_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_PRIVILEGE_ENABLED,
            SECURITY_ATTRIBUTES, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES,
            TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_EXISTING,
            PIPE_ACCESS_DUPLEX, READ_CONTROL, ReadFile, WRITE_DAC, WRITE_OWNER, WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            LibraryLoader::{GetProcAddress, LoadLibraryW},
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE,
                PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
            },
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                CreateEventW, GetCurrentProcess, GetExitCodeProcess, OpenProcess, OpenProcessToken,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                QueryFullProcessImageNameW, ResetEvent, WaitForSingleObject,
            },
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
                KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
                MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
                MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
                MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
                MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
            },
            Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::{SW_HIDE, XBUTTON1, XBUTTON2},
        },
    };

    use super::{
        ClientQueueState, ElevatedCommand, HANDSHAKE_ACK_OK, HANDSHAKE_MAGIC, HANDSHAKE_NONCE_LEN,
        HANDSHAKE_VERSION, PING_ACK_BYTE, PROTECTED_HELPER_DIR_SDDL, build_scheduled_task_xml,
        encode_base64, encode_command, encode_powershell_utf16le_base64, is_valid_windows_sid,
        pipe_name_for_sid, pipe_sddl_for_sid, read_command, release_held_with_retries,
        task_name_for_sid, task_sddl_for_sid,
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const SESSION_NONCE_TTL_MS: u64 = 30_000;
    const HANDSHAKE_IO_TIMEOUT_MS: u32 = 2_000;
    const WORKER_WRITE_TIMEOUT_MS: u32 = 500;
    const HELPER_APP_VERSION: &str = env!("CARGO_PKG_VERSION");

    #[derive(Debug, Serialize, Deserialize)]
    struct ElevatedSessionFile {
        nonce_hex: String,
        client_pid: u32,
        created_epoch_ms: u64,
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct ProtectedInstallRecord {
        /// Canonical executable path of the `unbezel-app.exe` binary authorized during UAC setup.
        client_exe_path: String,
        /// Application version string embedded in the protected helper copy.
        helper_version: String,
    }

    fn system32_dir() -> PathBuf {
        let mut buf = vec![0u16; 512];
        // SAFETY: Standard Win32 query for canonical System32 directory path.
        let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) as usize };
        if len > 0 && len < buf.len() {
            PathBuf::from(OsString::from_wide(&buf[..len]))
        } else {
            PathBuf::from(r"C:\Windows\System32")
        }
    }

    fn schtasks_exe_path() -> PathBuf {
        system32_dir().join("schtasks.exe")
    }

    fn powershell_exe_path() -> PathBuf {
        system32_dir()
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe")
    }

    /// Resolves `<SystemDrive>\ProgramData` strictly from kernel `GetSystemDirectoryW` without
    /// trusting process environment variables.
    fn program_data_dir() -> PathBuf {
        let sys = system32_dir();
        let s = sys.to_string_lossy();
        let root = if s.len() >= 2 && s.as_bytes()[1] == b':' {
            PathBuf::from(format!("{}\\", &s[..2]))
        } else {
            PathBuf::from(r"C:\")
        };
        root.join("ProgramData")
    }

    /// Administrator-only directory holding the verified elevated helper copy.
    pub fn protected_helper_dir() -> PathBuf {
        program_data_dir().join("Unbezel").join("elevated")
    }

    /// Canonical Administrator-only executable path executed by the High-IL Scheduled Task.
    pub fn protected_helper_exe_path() -> PathBuf {
        protected_helper_dir().join("unbezel-helper.exe")
    }

    /// Admin-only install record pinning the authorized client executable path and helper version.
    fn protected_install_record_path() -> PathBuf {
        protected_helper_dir().join("client-install.json")
    }

    fn session_file_path(user_sid: &str) -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let hash = super::fnv1a_64(user_sid.as_bytes());
        base.join("Unbezel")
            .join(format!("elevated-session-{hash:016x}.json"))
    }

    /// Diagnostic-only error file written by `--setup-elevated-helper` / `--remove-elevated-helper`
    /// when a step fails so the parent GUI surfaces the exact OS/COM error into `unbezel.log`.
    /// Never used for trust or authorization decisions.
    fn op_error_file_path() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map_or_else(std::env::temp_dir, PathBuf::from);
        base.join("Unbezel").join("elevated-op-error.txt")
    }

    /// Diagnostic-only error file written by `--elevated-input-helper` on startup/auth failure.
    fn helper_error_file_path() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map_or_else(std::env::temp_dir, PathBuf::from);
        base.join("Unbezel").join("elevated-helper-error.txt")
    }

    fn write_diag_error_file(path: &Path, msg: &str) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let compact = msg.trim().replace(['\r', '\n'], " ");
        let bounded: String = compact.chars().take(600).collect();
        let _ = std::fs::write(path, bounded.as_bytes());
    }

    fn read_and_clear_diag_error_file(path: &Path) -> Option<String> {
        let raw = std::fs::read_to_string(path).ok();
        let _ = std::fs::remove_file(path);
        raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
    }

    fn enable_token_privilege(name: &str) -> bool {
        let wide = to_wide_nul(name);
        // SAFETY: Standard Win32 privilege enable on the current process token (`SeRestorePrivilege`
        // / `SeTakeOwnershipPrivilege`) so `SetSecurityInfo` can assign `BUILTIN\Administrators`
        // as owner/group without `ERROR_INVALID_OWNER (1307)`.
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &raw mut token,
            ) == 0
            {
                return false;
            }
            let mut luid = LUID {
                LowPart: 0,
                HighPart: 0,
            };
            if LookupPrivilegeValueW(ptr::null(), wide.as_ptr(), &raw mut luid) == 0 {
                CloseHandle(token);
                return false;
            }
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let ok = AdjustTokenPrivileges(
                token,
                0,
                &raw const tp,
                size_of::<TOKEN_PRIVILEGES>() as u32,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            let err = io::Error::last_os_error().raw_os_error();
            CloseHandle(token);
            ok != 0 && err == Some(0)
        }
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn now_epoch_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }

    fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
        let mut out = [0u8; N];
        // SAFETY: Standard Win32 CNG system-preferred CSPRNG into valid `N`-byte buffer.
        let status = unsafe {
            BCryptGenRandom(
                ptr::null_mut(),
                out.as_mut_ptr(),
                N as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            return Err(format!("BCryptGenRandom failed (status=0x{status:08x})"));
        }
        Ok(out)
    }

    fn hex_encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    fn hex_decode_32(hex: &str) -> Option<[u8; 32]> {
        if hex.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(out)
    }

    fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
        let mut diff = 0u8;
        for i in 0..32 {
            diff |= a[i] ^ b[i];
        }
        diff == 0
    }

    struct ScopedHandle(HANDLE);

    impl Drop for ScopedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: Closes owned Win32 handle once on drop.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn open_no_reparse_handle(path: &Path, access: u32, is_dir: bool) -> Result<ScopedHandle, String> {
        let wide = to_wide_nul(&path.to_string_lossy());
        let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
        if is_dir {
            flags |= FILE_FLAG_BACKUP_SEMANTICS;
        }
        // SAFETY: Opens existing path without following symlinks/junctions so attributes & ACLs
        // are inspected and mutated atomically on the opened handle.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                flags,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(format!(
                "open handle for {} failed: {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }
        let scoped = ScopedHandle(handle);
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: Queries attributes directly on the opened handle.
        if unsafe { GetFileInformationByHandle(scoped.0, &raw mut info) } == 0 {
            return Err(format!(
                "GetFileInformationByHandle failed for {}: {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "refusing reparse point / junction at {}",
                path.display()
            ));
        }
        let actual_dir = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
        if actual_dir != is_dir {
            return Err(format!(
                "unexpected object type at {} (expected dir={is_dir})",
                path.display()
            ));
        }
        Ok(scoped)
    }

    /// Sets Owner=`BA`, Group=`BA`, and Protected DACL `BA/SY Full Control` directly on an open
    /// Win32 file/directory handle (`SetSecurityInfo`), preventing unelevated owners from retaining
    /// `WRITE_DAC` or racing path-based ACL calls.
    fn apply_protected_security_to_handle(handle: HANDLE) -> Result<(), String> {
        let sddl_w = to_wide_nul(PROTECTED_HELPER_DIR_SDDL);
        // SAFETY: Parses constant SDDL string into owner, group, and protected DACL and applies
        // them directly onto `handle` via `SetSecurityInfo`.
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &raw mut sd,
                ptr::null_mut(),
            ) == 0
                || sd.is_null()
            {
                return Err("ConvertStringSecurityDescriptorToSecurityDescriptorW failed".to_owned());
            }
            let mut owner: PSID = ptr::null_mut();
            let mut owner_defaulted = 0i32;
            let mut group: PSID = ptr::null_mut();
            let mut group_defaulted = 0i32;
            let mut dacl_present = 0i32;
            let mut dacl_defaulted = 0i32;
            let mut dacl: *mut ACL = ptr::null_mut();
            let ok_owner = GetSecurityDescriptorOwner(sd, &raw mut owner, &raw mut owner_defaulted);
            let ok_group = GetSecurityDescriptorGroup(sd, &raw mut group, &raw mut group_defaulted);
            let ok_dacl = GetSecurityDescriptorDacl(
                sd,
                &raw mut dacl_present,
                &raw mut dacl,
                &raw mut dacl_defaulted,
            );
            if ok_owner == 0
                || owner.is_null()
                || ok_group == 0
                || group.is_null()
                || ok_dacl == 0
                || dacl_present == 0
                || dacl.is_null()
            {
                LocalFree(sd);
                return Err("extract owner/group/DACL from SDDL failed".to_owned());
            }
            let err = SetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | GROUP_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                owner,
                group,
                dacl,
                ptr::null_mut(),
            );
            LocalFree(sd);
            if err != 0 {
                return Err(format!("SetSecurityInfo failed (code={err})"));
            }
        }
        Ok(())
    }

    fn ensure_secure_admin_dir(dir: &Path) -> Result<(), String> {
        match std::fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("create {} failed: {e}", dir.display())),
        }
        let handle = if let Ok(h) =
            open_no_reparse_handle(dir, READ_CONTROL | WRITE_DAC | WRITE_OWNER, true)
        {
            h
        } else {
            // If an existing directory had a restrictive non-admin DACL, take ownership first
            // (with `SeTakeOwnershipPrivilege`/`SeRestorePrivilege`), then reopen for full ACL lock.
            if let Ok(own_h) = open_no_reparse_handle(dir, WRITE_OWNER, true) {
                let sddl_w = to_wide_nul(PROTECTED_HELPER_DIR_SDDL);
                // SAFETY: Parses constant SDDL owner SID and assigns `BUILTIN\Administrators`.
                unsafe {
                    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
                    if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        sddl_w.as_ptr(),
                        SDDL_REVISION_1,
                        &raw mut sd,
                        ptr::null_mut(),
                    ) != 0
                        && !sd.is_null()
                    {
                        let mut owner: PSID = ptr::null_mut();
                        let mut owner_defaulted = 0i32;
                        if GetSecurityDescriptorOwner(
                            sd,
                            &raw mut owner,
                            &raw mut owner_defaulted,
                        ) != 0
                            && !owner.is_null()
                        {
                            let _ = SetSecurityInfo(
                                own_h.0,
                                SE_FILE_OBJECT,
                                OWNER_SECURITY_INFORMATION,
                                owner,
                                ptr::null_mut(),
                                ptr::null_mut(),
                                ptr::null_mut(),
                            );
                        }
                        LocalFree(sd);
                    }
                }
            }
            open_no_reparse_handle(dir, READ_CONTROL | WRITE_DAC | WRITE_OWNER, true)?
        };
        apply_protected_security_to_handle(handle.0)
    }

    fn atomic_replace_file(staged: &Path, dest: &Path) -> Result<(), String> {
        if dest.symlink_metadata().is_ok() {
            // Validate existing destination is not a reparse point before replacing.
            let _ = open_no_reparse_handle(dest, READ_CONTROL, false)?;
        }
        let src_w = to_wide_nul(&staged.to_string_lossy());
        let dst_w = to_wide_nul(&dest.to_string_lossy());
        let mut last_err = None;
        for attempt in 0..10 {
            // SAFETY: Atomic same-volume replacement with write-through.
            let ok = unsafe {
                MoveFileExW(
                    src_w.as_ptr(),
                    dst_w.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok != 0 {
                let locked =
                    open_no_reparse_handle(dest, READ_CONTROL | WRITE_DAC | WRITE_OWNER, false)?;
                apply_protected_security_to_handle(locked.0)?;
                return Ok(());
            }
            last_err = Some(io::Error::last_os_error());
            if attempt < 9 {
                std::thread::sleep(Duration::from_millis(80));
            }
        }
        let _ = std::fs::remove_file(staged);
        Err(format!(
            "MoveFileExW {} -> {} failed: {}",
            staged.display(),
            dest.display(),
            last_err.map_or_else(|| "unknown error".to_owned(), |e| e.to_string())
        ))
    }

    fn write_protected_file_bytes(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<(), String> {
        let rand = hex_encode(&random_bytes::<8>()?);
        let staged = dir.join(format!(".unbezel-stage-{}-{rand}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .access_mode(GENERIC_WRITE | READ_CONTROL | WRITE_DAC | WRITE_OWNER)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&staged)
            .map_err(|e| format!("create exclusive staging file failed: {e}"))?;
        if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&staged);
            return Err(format!("write staging file failed: {e}"));
        }
        let handle = file.as_raw_handle() as HANDLE;
        // Apply strict owner/ACL directly on the staged handle before closing & publishing.
        let sec_res = apply_protected_security_to_handle(handle);
        drop(file);
        if let Err(e) = sec_res {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
        atomic_replace_file(&staged, dest)
    }

    fn install_protected_helper_copy(source_exe: &Path) -> Result<PathBuf, String> {
        // Validate every ancestor component of the protected hierarchy using handles (no reparse points).
        let prog_data = program_data_dir();
        let _pd_handle = open_no_reparse_handle(&prog_data, READ_CONTROL, true)?;

        let root_dir = prog_data.join("Unbezel");
        ensure_secure_admin_dir(&root_dir)?;

        let dir = protected_helper_dir();
        ensure_secure_admin_dir(&dir)?;

        // Read source executable from a validated non-reparse handle into an exclusively created
        // staging file inside the already-locked Admin-only directory, then commit atomically.
        let _src_guard = open_no_reparse_handle(source_exe, READ_CONTROL, false)?;
        let mut src_file = std::fs::File::open(source_exe)
            .map_err(|e| format!("open source helper binary failed: {e}"))?;

        let rand = hex_encode(&random_bytes::<8>()?);
        let staged = dir.join(format!("unbezel-helper-{}-{rand}.tmp", std::process::id()));
        let mut dst_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .access_mode(GENERIC_WRITE | READ_CONTROL | WRITE_DAC | WRITE_OWNER)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&staged)
            .map_err(|e| format!("create exclusive helper staging file failed: {e}"))?;
        if let Err(e) = io::copy(&mut src_file, &mut dst_file).and_then(|_| dst_file.sync_all()) {
            drop(dst_file);
            let _ = std::fs::remove_file(&staged);
            return Err(format!("copy helper binary failed: {e}"));
        }
        let staged_sec = apply_protected_security_to_handle(dst_file.as_raw_handle() as HANDLE);
        drop(dst_file);
        if let Err(e) = staged_sec {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }

        let dest = protected_helper_exe_path();
        atomic_replace_file(&staged, &dest)?;

        // Persist canonical client executable path & helper version in Admin-only metadata.
        let canonical_client = std::fs::canonicalize(source_exe)
            .unwrap_or_else(|_| source_exe.to_path_buf());
        let record = ProtectedInstallRecord {
            client_exe_path: normalize_win_path(&canonical_client),
            helper_version: HELPER_APP_VERSION.to_owned(),
        };
        let record_bytes = serde_json::to_vec(&record)
            .map_err(|e| format!("encode install record failed: {e}"))?;
        write_protected_file_bytes(&dir, &protected_install_record_path(), &record_bytes)?;

        Ok(dest)
    }

    fn read_protected_install_record() -> Option<ProtectedInstallRecord> {
        let path = protected_install_record_path();
        let _guard = open_no_reparse_handle(&path, READ_CONTROL, false).ok()?;
        let raw = std::fs::read_to_string(&path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    /// Returns `true` when the current Windows process holds an elevated (Administrator) token.
    pub fn is_process_elevated() -> bool {
        // SAFETY: Read-only Win32 token elevation query on the current process.
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) == 0 {
                return false;
            }
            let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut ret_len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                (&raw mut elev).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &raw mut ret_len,
            );
            CloseHandle(token);
            ok != 0 && elev.TokenIsElevated != 0
        }
    }

    /// Queries the current Windows user's canonical SID string (e.g. `S-1-5-21-...`).
    pub fn current_user_sid() -> Result<String, String> {
        // SAFETY: Standard Win32 `OpenProcessToken` + `GetTokenInformation(TokenUser)` + `ConvertSidToStringSidW`.
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) == 0 {
                return Err("OpenProcessToken failed".to_owned());
            }
            let mut needed = 0u32;
            let _ = GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &raw mut needed);
            if needed == 0 {
                CloseHandle(token);
                return Err("GetTokenInformation(TokenUser) returned 0 length".to_owned());
            }
            let words = (needed as usize).div_ceil(size_of::<u64>());
            let mut buf = vec![0u64; words];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &raw mut needed,
            );
            CloseHandle(token);
            if ok == 0 {
                return Err("GetTokenInformation(TokenUser) failed".to_owned());
            }
            let user = &*(buf.as_ptr().cast::<TOKEN_USER>());
            let mut sid_w: *mut u16 = ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &raw mut sid_w) == 0 || sid_w.is_null() {
                return Err("ConvertSidToStringSidW failed".to_owned());
            }
            let mut len = 0usize;
            while *sid_w.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(sid_w, len);
            let sid = String::from_utf16_lossy(slice);
            LocalFree(sid_w.cast());
            if !is_valid_windows_sid(&sid) {
                return Err(format!("invalid Windows SID format: {sid}"));
            }
            Ok(sid)
        }
    }

    fn query_process_image_path(pid: u32) -> Option<PathBuf> {
        // SAFETY: Read-only Win32 query for full executable image path of `pid`.
        unsafe {
            let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc.is_null() {
                return None;
            }
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(proc, 0, buf.as_mut_ptr(), &raw mut len);
            CloseHandle(proc);
            if ok == 0 || len == 0 {
                return None;
            }
            Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
        }
    }

    fn normalize_win_path(p: &Path) -> String {
        let s = p.to_string_lossy();
        s.strip_prefix(r"\\?\")
            .unwrap_or(&s)
            .to_ascii_lowercase()
    }

    fn same_executable_path(a: &Path, b: &Path) -> bool {
        let ca = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
        let cb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
        normalize_win_path(&ca) == normalize_win_path(&cb)
    }

    /// Checks whether the current user's per-SID elevated input scheduled task is installed.
    pub fn is_scheduled_task_installed() -> bool {
        let Ok(sid) = current_user_sid() else {
            return false;
        };
        let task_name = task_name_for_sid(&sid);
        Command::new(schtasks_exe_path())
            .args(["/Query", "/TN", &task_name])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    /// Triggers a single UAC prompt to install the protected helper copy and register the per-SID task,
    /// waiting for the elevated setup child process to finish and returning any exact failure reason.
    pub fn trigger_setup_scheduled_task_uac() -> Result<(), String> {
        let sid = current_user_sid()?;
        let exe = std::env::current_exe()
            .map_err(|e| format!("resolve current executable failed: {e}"))?;
        let args = format!("--setup-elevated-helper --user-sid {sid}");
        shell_execute_runas_and_wait(&exe, &args)
    }

    /// Triggers a single UAC prompt to remove the current user's per-SID scheduled task, waiting
    /// for the elevated child process to complete.
    pub fn trigger_remove_scheduled_task_uac() -> Result<(), String> {
        let sid = current_user_sid()?;
        let exe = std::env::current_exe()
            .map_err(|e| format!("resolve current executable failed: {e}"))?;
        let args = format!("--remove-elevated-helper --user-sid {sid}");
        shell_execute_runas_and_wait(&exe, &args)
    }

    fn shell_execute_runas_and_wait(exe: &Path, args: &str) -> Result<(), String> {
        let err_path = op_error_file_path();
        let _ = std::fs::remove_file(&err_path);

        let verb = to_wide_nul("runas");
        let file = to_wide_nul(&exe.to_string_lossy());
        let params = to_wide_nul(args);
        // SAFETY: Standard Win32 `ShellExecuteExW` with `SEE_MASK_NOCLOSEPROCESS` so we can detect
        // UAC cancellation immediately and wait for the exact exit code of the elevated process.
        unsafe {
            let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
            sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
            sei.fMask = SEE_MASK_NOCLOSEPROCESS;
            sei.lpVerb = verb.as_ptr();
            sei.lpFile = file.as_ptr();
            sei.lpParameters = params.as_ptr();
            sei.nShow = SW_HIDE;
            if ShellExecuteExW(&raw mut sei) == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_CANCELLED.cast_signed()) {
                    return Err("已取消 UAC 管理员授权".to_owned());
                }
                return Err(format!("启动 UAC 管理员授权失败：{err}"));
            }
            if sei.hProcess.is_null() {
                return Err("启动 UAC 管理员进程后未返回进程句柄".to_owned());
            }
            let wait = WaitForSingleObject(sei.hProcess, 30_000);
            if wait != WAIT_OBJECT_0 {
                CloseHandle(sei.hProcess);
                return Err("等待管理员配置进程完成超时（30 秒）".to_owned());
            }
            let mut exit_code = 1u32;
            let got_code = GetExitCodeProcess(sei.hProcess, &raw mut exit_code) != 0;
            CloseHandle(sei.hProcess);
            if !got_code {
                return Err("读取管理员配置进程退出码失败".to_owned());
            }
            if exit_code != 0 {
                let detail = read_and_clear_diag_error_file(&err_path);
                let msg = match (exit_code, detail) {
                    (20, Some(d)) => d,
                    (20, None) => {
                        "当前 Windows 登录账户不是管理员（使用了其他管理员账户提权），无法为当前会话创建免 UAC 计划任务".to_owned()
                    }
                    (_, Some(d)) => format!("管理员配置失败（exit={exit_code}）：{d}"),
                    (_, None) => format!("管理员配置失败（exit={exit_code}）"),
                };
                return Err(msg);
            }
            let _ = std::fs::remove_file(&err_path);
        }
        Ok(())
    }

    fn parse_requested_user_sid() -> Option<String> {
        let args: Vec<String> = std::env::args().collect();
        args.windows(2)
            .find(|w| w[0] == "--user-sid")
            .map(|w| w[1].clone())
            .filter(|s| is_valid_windows_sid(s))
    }

    /// Runs inside the elevated `--setup-elevated-helper` invocation:
    /// 1. Verifies elevation and confirms the elevated account SID matches the requesting user SID
    ///    (rejecting Standard User Over-the-Shoulder UAC cleanly).
    /// 2. Enables `SeRestorePrivilege` and `SeTakeOwnershipPrivilege` so `SetSecurityInfo` can
    ///    assign `BUILTIN\Administrators` ownership reliably without `ERROR_INVALID_OWNER`.
    /// 3. Copies the binary into `%ProgramData%\Unbezel\elevated\unbezel-helper.exe` with strict
    ///    Admin+SYSTEM-only DACL (`O:BAG:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)`).
    /// 4. Registers the per-SID task via Task Scheduler 2.0 COM (`Schedule.Service`) using
    ///    `powershell.exe -EncodedCommand` (zero console APIs, zero temp XML files).
    pub fn run_setup_elevated_helper_cli() -> i32 {
        let err_path = op_error_file_path();
        let _ = std::fs::remove_file(&err_path);

        if !is_process_elevated() {
            write_diag_error_file(&err_path, "setup process is not elevated");
            return 2;
        }
        let sid = match current_user_sid() {
            Ok(s) => s,
            Err(e) => {
                write_diag_error_file(&err_path, &format!("current_user_sid: {e}"));
                return 3;
            }
        };
        if let Some(req_sid) = parse_requested_user_sid()
            && req_sid != sid
        {
            // Standard user elevated via another Administrator's credentials: a task for that admin
            // SID cannot grant High IL to the non-admin user's session.
            write_diag_error_file(
                &err_path,
                "当前 Windows 登录账户不是管理员（使用了其他管理员账户提权），计划任务无法为非管理员会话提供高权限助手",
            );
            return 20;
        }
        let _ = enable_token_privilege("SeTakeOwnershipPrivilege");
        let _ = enable_token_privilege("SeRestorePrivilege");

        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                write_diag_error_file(&err_path, &format!("current_exe: {e}"));
                return 4;
            }
        };
        let protected_exe = match install_protected_helper_copy(&exe) {
            Ok(p) => p,
            Err(e) => {
                write_diag_error_file(&err_path, &format!("install_protected_helper_copy: {e}"));
                return 5;
            }
        };
        let exe_str = protected_exe.to_string_lossy();
        let task_name = task_name_for_sid(&sid);
        let xml = build_scheduled_task_xml(&sid, &exe_str);
        let xml_b64 = encode_base64(xml.as_bytes());
        let sddl = task_sddl_for_sid(&sid);

        // Register via Task Scheduler 2.0 COM (`Schedule.Service`) using `-EncodedCommand` so we
        // never touch Win32 console handles (`[Console]::InputEncoding` throws `The handle is
        // invalid` under `CREATE_NO_WINDOW`) and never create mutable temp XML files on disk.
        let ps_script = format!(
            "$ErrorActionPreference = 'Stop'; \
             $xml = [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String('{xml_b64}')); \
             $svc = New-Object -ComObject Schedule.Service; \
             $svc.Connect(); \
             $root = $svc.GetFolder('\\'); \
             $null = $root.RegisterTask('{}', $xml, 6, $null, $null, 3, '{}')",
            task_name.replace('\'', "''"),
            sddl.replace('\'', "''"),
        );
        let encoded_ps = encode_powershell_utf16le_base64(&ps_script);

        let output = match Command::new(powershell_exe_path())
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-EncodedCommand",
                &encoded_ps,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            Ok(o) => o,
            Err(e) => {
                write_diag_error_file(&err_path, &format!("spawn powershell.exe failed: {e}"));
                return 6;
            }
        };
        if output.status.success() {
            0
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail = if !stderr.trim().is_empty() {
                stderr.trim().to_owned()
            } else if !stdout.trim().is_empty() {
                stdout.trim().to_owned()
            } else {
                format!("powershell exited with status {}", output.status)
            };
            write_diag_error_file(&err_path, &format!("RegisterTask failed: {detail}"));
            8
        }
    }

    /// Runs inside the elevated `--remove-elevated-helper` invocation to delete the per-SID task
    /// (and clean up the protected helper copy when no other Unbezel elevated tasks remain).
    pub fn run_remove_elevated_helper_cli() -> i32 {
        let err_path = op_error_file_path();
        let _ = std::fs::remove_file(&err_path);

        if !is_process_elevated() {
            write_diag_error_file(&err_path, "remove process is not elevated");
            return 2;
        }
        let sid = match current_user_sid() {
            Ok(s) => s,
            Err(e) => {
                write_diag_error_file(&err_path, &format!("current_user_sid: {e}"));
                return 3;
            }
        };
        let target_sid = parse_requested_user_sid().unwrap_or(sid);
        let task_name = task_name_for_sid(&target_sid);
        let del_out = Command::new(schtasks_exe_path())
            .args(["/Delete", "/F", "/TN", &task_name])
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        // Also clean up any legacy global task name from earlier builds if present.
        let _ = Command::new(schtasks_exe_path())
            .args(["/Delete", "/F", "/TN", super::ELEVATED_TASK_PREFIX])
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        // Remove the protected helper copy only if no other per-SID Unbezel elevated tasks exist.
        let other_tasks_exist = Command::new(schtasks_exe_path())
            .args(["/Query", "/FO", "LIST"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .is_ok_and(|o| {
                String::from_utf8_lossy(&o.stdout).contains(super::ELEVATED_TASK_PREFIX)
            });
        if !other_tasks_exist {
            let _ = std::fs::remove_file(protected_helper_exe_path());
            let _ = std::fs::remove_file(protected_install_record_path());
        }

        match del_out {
            Ok(o) if o.status.success() => 0,
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                let stdout = String::from_utf8_lossy(&o.stdout);
                let detail = if stderr.trim().is_empty() {
                    stdout.trim().to_owned()
                } else {
                    stderr.trim().to_owned()
                };
                write_diag_error_file(&err_path, &format!("schtasks /Delete failed: {detail}"));
                1
            }
            Err(e) => {
                write_diag_error_file(&err_path, &format!("spawn schtasks /Delete failed: {e}"));
                1
            }
        }
    }

    /// Overlapped Win32 Named Pipe wrapper supporting deadline-bounded reads/writes and external
    /// cancellation via `CancelIoEx`.
    #[derive(Debug)]
    struct OverlappedPipe {
        handle: HANDLE,
        event: HANDLE,
    }

    // SAFETY: Win32 handles owned exclusively by a single worker or server thread.
    unsafe impl Send for OverlappedPipe {}

    impl OverlappedPipe {
        fn new(handle: HANDLE) -> io::Result<Self> {
            // SAFETY: Creates a manual-reset unnamed Win32 event object for overlapped I/O.
            let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
            if event.is_null() {
                // SAFETY: Close owned pipe handle on failure so nothing leaks.
                unsafe {
                    CloseHandle(handle);
                }
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle, event })
        }

        fn raw_handle_isize(&self) -> isize {
            self.handle as isize
        }

        fn read_some_timeout(&mut self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
            // SAFETY: Overlapped `ReadFile` backed by our owned manual-reset event handle.
            unsafe {
                ResetEvent(self.event);
                let mut ov: OVERLAPPED = std::mem::zeroed();
                ov.hEvent = self.event;
                let mut read = 0u32;
                let ok = ReadFile(
                    self.handle,
                    buf.as_mut_ptr(),
                    buf.len().min(u32::MAX as usize) as u32,
                    &raw mut read,
                    &raw mut ov,
                );
                if ok != 0 {
                    return Ok(read as usize);
                }
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(ERROR_IO_PENDING.cast_signed()) {
                    return Err(err);
                }
                let wait = WaitForSingleObject(self.event, timeout_ms);
                if wait != WAIT_OBJECT_0 {
                    CancelIoEx(self.handle, &raw const ov);
                    let mut ignored = 0u32;
                    let _ = GetOverlappedResult(self.handle, &raw const ov, &raw mut ignored, 1);
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "named pipe read timed out or cancelled",
                    ));
                }
                if GetOverlappedResult(self.handle, &raw const ov, &raw mut read, 0) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(read as usize)
            }
        }

        fn read_exact_timeout(&mut self, mut buf: &mut [u8], timeout_ms: u32) -> io::Result<()> {
            let deadline = if timeout_ms == u32::MAX {
                None
            } else {
                Some(Instant::now() + Duration::from_millis(u64::from(timeout_ms)))
            };
            while !buf.is_empty() {
                let rem_ms = match deadline {
                    None => u32::MAX,
                    Some(dl) => {
                        let rem = dl.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "named pipe read_exact deadline expired",
                            ));
                        }
                        rem.as_millis().min(u128::from(u32::MAX - 1)) as u32
                    }
                };
                let n = self.read_some_timeout(buf, rem_ms)?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "named pipe closed",
                    ));
                }
                buf = &mut buf[n..];
            }
            Ok(())
        }

        fn write_all_timeout(&mut self, mut buf: &[u8], timeout_ms: u32) -> io::Result<()> {
            let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
            while !buf.is_empty() {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "named pipe write deadline expired",
                    ));
                }
                let rem_ms = rem.as_millis().min(u128::from(u32::MAX - 1)) as u32;
                // SAFETY: Overlapped `WriteFile` backed by our owned manual-reset event handle.
                let written = unsafe {
                    ResetEvent(self.event);
                    let mut ov: OVERLAPPED = std::mem::zeroed();
                    ov.hEvent = self.event;
                    let mut n = 0u32;
                    let ok = WriteFile(
                        self.handle,
                        buf.as_ptr(),
                        buf.len().min(u32::MAX as usize) as u32,
                        &raw mut n,
                        &raw mut ov,
                    );
                    if ok != 0 {
                        n as usize
                    } else {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error() != Some(ERROR_IO_PENDING.cast_signed()) {
                            return Err(err);
                        }
                        let wait = WaitForSingleObject(self.event, rem_ms);
                        if wait != WAIT_OBJECT_0 {
                            CancelIoEx(self.handle, &raw const ov);
                            let mut ignored = 0u32;
                            let _ =
                                GetOverlappedResult(self.handle, &raw const ov, &raw mut ignored, 1);
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "named pipe write timed out",
                            ));
                        }
                        if GetOverlappedResult(self.handle, &raw const ov, &raw mut n, 0) == 0 {
                            return Err(io::Error::last_os_error());
                        }
                        n as usize
                    }
                };
                if written == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "named pipe wrote 0 bytes",
                    ));
                }
                buf = &buf[written..];
            }
            Ok(())
        }
    }

    impl Drop for OverlappedPipe {
        fn drop(&mut self) {
            // SAFETY: Closes owned event and pipe handles once on drop.
            unsafe {
                if !self.event.is_null() {
                    CloseHandle(self.event);
                }
                if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
                    CloseHandle(self.handle);
                }
            }
        }
    }

    struct TimeoutReader<'a> {
        pipe: &'a mut OverlappedPipe,
        timeout_ms: u32,
    }

    impl Read for TimeoutReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.pipe.read_some_timeout(buf, self.timeout_ms)
        }
    }

    /// Non-blocking, deadline-bounded client communicating with the running High-IL helper on a
    /// dedicated worker thread so `DeskHubRuntime` and GUI shutdown can never stall on pipe I/O.
    #[derive(Debug)]
    pub struct ElevatedPipeClient {
        queue_state: Arc<(Mutex<ClientQueueState>, Condvar)>,
        connected: Arc<AtomicBool>,
        pipe_cancel_lock: Arc<Mutex<isize>>,
        helper_failed_count: Arc<AtomicU64>,
        server_pid: u32,
        worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    #[derive(Debug)]
    pub enum ConnectElevatedError {
        /// The protected helper binary is installed but runs an older/incompatible version.
        Outdated(String),
        /// Any other connection, authentication, or task-scheduler error.
        Other(String),
    }

    impl ElevatedPipeClient {
        /// Launches the registered High-IL helper via Task Scheduler (zero UAC) and completes
        /// mutually authenticated Named Pipe setup (verifying the server is our Admin-protected
        /// `<SystemDrive>\ProgramData\Unbezel\elevated\unbezel-helper.exe` BEFORE sending the nonce,
        /// and checking helper version compatibility).
        #[allow(clippy::too_many_lines)]
        pub fn launch_and_connect() -> Result<Arc<Self>, ConnectElevatedError> {
            let sid = current_user_sid().map_err(ConnectElevatedError::Other)?;
            let task_name = task_name_for_sid(&sid);
            let pipe_name = pipe_name_for_sid(&sid);
            let expected_server_exe = protected_helper_exe_path();

            let nonce = random_bytes::<HANDSHAKE_NONCE_LEN>().map_err(ConnectElevatedError::Other)?;
            let sess_path = session_file_path(&sid);
            if let Some(parent) = sess_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let sess = ElevatedSessionFile {
                nonce_hex: hex_encode(&nonce),
                client_pid: std::process::id(),
                created_epoch_ms: now_epoch_ms(),
            };
            let encoded = serde_json::to_vec(&sess)
                .map_err(|e| ConnectElevatedError::Other(e.to_string()))?;
            std::fs::write(&sess_path, encoded).map_err(|e| {
                ConnectElevatedError::Other(format!("write elevated session file failed: {e}"))
            })?;

            let helper_err_path = helper_error_file_path();
            let _ = std::fs::remove_file(&helper_err_path);

            // Trigger the per-SID task without UAC using canonical System32 schtasks.exe.
            let run_out = Command::new(schtasks_exe_path())
                .args(["/Run", "/TN", &task_name])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| {
                    ConnectElevatedError::Other(format!("run scheduled task failed: {e}"))
                })?;
            if !run_out.status.success() {
                let _ = std::fs::remove_file(&sess_path);
                let stderr = String::from_utf8_lossy(&run_out.stderr);
                let stdout = String::from_utf8_lossy(&run_out.stdout);
                let detail = if stderr.trim().is_empty() {
                    stdout.trim()
                } else {
                    stderr.trim()
                };
                return Err(ConnectElevatedError::Other(format!(
                    "触发提权输入助手计划任务失败：{detail}"
                )));
            }

            let pipe_w = to_wide_nul(&pipe_name);
            let deadline = Instant::now() + Duration::from_secs(6);
            let mut handle: HANDLE = INVALID_HANDLE_VALUE;
            let mut last_open_err: Option<io::Error> = None;
            while Instant::now() < deadline {
                // SAFETY: Attempts to open our per-user overlapped Named Pipe handle.
                let h = unsafe {
                    CreateFileW(
                        pipe_w.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        ptr::null(),
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                        ptr::null_mut(),
                    )
                };
                if h != INVALID_HANDLE_VALUE && !h.is_null() {
                    handle = h;
                    break;
                }
                last_open_err = Some(io::Error::last_os_error());
                // SAFETY: Brief wait for pipe availability before retrying.
                unsafe {
                    WaitNamedPipeW(pipe_w.as_ptr(), 60);
                }
                std::thread::sleep(Duration::from_millis(35));
            }

            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                let _ = std::fs::remove_file(&sess_path);
                let helper_detail = read_and_clear_diag_error_file(&helper_err_path);
                let open_detail =
                    last_open_err.map_or_else(|| "unknown".to_owned(), |e| e.to_string());
                let msg = match helper_detail {
                    Some(hd) => format!("等待提权输入助手启动失败（helper: {hd}; open: {open_detail}）"),
                    None => format!("等待提权输入助手启动超时（open: {open_detail}）"),
                };
                return Err(ConnectElevatedError::Other(msg));
            }

            // Mutual authentication Gate 1 (Client -> Server): verify server PID & canonical
            // Admin-protected executable path BEFORE writing a single byte of the nonce!
            let mut server_pid = 0u32;
            // SAFETY: Queries server PID on the connected Named Pipe handle.
            let pid_ok = unsafe { GetNamedPipeServerProcessId(handle, &raw mut server_pid) != 0 };
            let server_verified = pid_ok
                && query_process_image_path(server_pid)
                    .is_some_and(|p| same_executable_path(&p, &expected_server_exe));
            if !server_verified {
                // SAFETY: Close unverified pipe handle immediately without transmitting nonce.
                unsafe {
                    CloseHandle(handle);
                }
                let _ = std::fs::remove_file(&sess_path);
                return Err(ConnectElevatedError::Other(
                    "提权输入助手服务端身份校验失败（已拒绝连接）".to_owned(),
                ));
            }

            let mut pipe = OverlappedPipe::new(handle).map_err(|e| {
                ConnectElevatedError::Other(format!("初始化提权助手管道事件失败: {e}"))
            })?;
            let mut hs = [0u8; 5 + HANDSHAKE_NONCE_LEN];
            hs[0..4].copy_from_slice(&HANDSHAKE_MAGIC);
            hs[4] = HANDSHAKE_VERSION;
            hs[5..].copy_from_slice(&nonce);
            if let Err(e) = pipe.write_all_timeout(&hs, HANDSHAKE_IO_TIMEOUT_MS) {
                let _ = std::fs::remove_file(&sess_path);
                return Err(ConnectElevatedError::Other(format!(
                    "发送提权助手握手失败: {e}"
                )));
            }
            let mut ack_hdr = [0u8; 2];
            if let Err(e) = pipe.read_exact_timeout(&mut ack_hdr, HANDSHAKE_IO_TIMEOUT_MS) {
                let _ = std::fs::remove_file(&sess_path);
                // Server path matched our protected helper, so EOF/mismatch during handshake
                // typically indicates an older helper copy from before an app update.
                return Err(ConnectElevatedError::Outdated(format!(
                    "提权输入助手协议不兼容或版本已过期（{e}），请在「系统权限」点击「更新助手」"
                )));
            }
            let _ = std::fs::remove_file(&sess_path);
            if ack_hdr[0] != HANDSHAKE_ACK_OK {
                return Err(ConnectElevatedError::Other(
                    "提权助手拒绝握手认证".to_owned(),
                ));
            }
            let ver_len = usize::from(ack_hdr[1]);
            if ver_len == 0 || ver_len > 64 {
                return Err(ConnectElevatedError::Outdated(
                    "提权输入助手版本信息异常，请在「系统权限」点击「更新助手」".to_owned(),
                ));
            }
            let mut ver_buf = vec![0u8; ver_len];
            if let Err(e) = pipe.read_exact_timeout(&mut ver_buf, HANDSHAKE_IO_TIMEOUT_MS) {
                return Err(ConnectElevatedError::Other(format!(
                    "读取提权助手版本信息失败: {e}"
                )));
            }
            let server_version = String::from_utf8_lossy(&ver_buf);
            if server_version != HELPER_APP_VERSION {
                // Ask the stale helper to exit cleanly before surfacing repair prompt.
                let mut wire = Vec::with_capacity(4);
                if encode_command(&ElevatedCommand::Shutdown, &mut wire).is_ok() {
                    let _ = pipe.write_all_timeout(&wire, 300);
                }
                drop(pipe);
                let _ = wait_process_exit(server_pid, Duration::from_millis(800));
                return Err(ConnectElevatedError::Outdated(format!(
                    "提权输入助手版本已过期（助手 v{server_version}，当前应用 v{HELPER_APP_VERSION}），请在「系统权限」点击「更新助手」"
                )));
            }

            let queue_state = Arc::new((Mutex::new(ClientQueueState::new()), Condvar::new()));
            let connected = Arc::new(AtomicBool::new(true));
            let pipe_cancel_lock = Arc::new(Mutex::new(pipe.raw_handle_isize()));
            let helper_failed_count = Arc::new(AtomicU64::new(0));

            let worker_q = Arc::clone(&queue_state);
            let worker_conn = Arc::clone(&connected);
            let worker_cancel = Arc::clone(&pipe_cancel_lock);
            let worker_failed = Arc::clone(&helper_failed_count);
            let worker_handle = std::thread::Builder::new()
                .name("unbezel-elevated-pipe-client".to_owned())
                .spawn(move || {
                    run_client_worker(
                        pipe,
                        &worker_q,
                        &worker_conn,
                        &worker_cancel,
                        &worker_failed,
                    );
                })
                .map_err(|e| {
                    ConnectElevatedError::Other(format!("spawn elevated pipe worker failed: {e}"))
                })?;

            Ok(Arc::new(Self {
                queue_state,
                connected,
                pipe_cancel_lock,
                helper_failed_count,
                server_pid,
                worker: Mutex::new(Some(worker_handle)),
            }))
        }

        pub fn is_connected(&self) -> bool {
            self.connected.load(Ordering::Acquire)
        }

        pub fn helper_failed_count(&self) -> u64 {
            self.helper_failed_count.load(Ordering::Relaxed)
        }

        /// Enqueues an input command without ever blocking on pipe I/O.
        pub fn send(&self, cmd: &ElevatedCommand) -> Result<(), String> {
            if !self.is_connected() {
                return Err("elevated helper pipe closed".to_owned());
            }
            // Validate frame caps upfront so oversized commands fail explicitly before enqueueing.
            if let ElevatedCommand::TypeUnicode { utf16_units } = cmd
                && utf16_units.len() > super::MAX_TYPE_UTF16_UNITS
            {
                return Err(format!(
                    "TypeUnicode payload ({} units) exceeds helper frame limit",
                    utf16_units.len()
                ));
            }
            let (lock, cvar) = &*self.queue_state;
            let mut guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.shutdown || !self.is_connected() {
                return Err("elevated helper pipe shutting down".to_owned());
            }
            if let Err(err) = guard.enqueue(cmd) {
                self.connected.store(false, Ordering::Release);
                cvar.notify_one();
                return Err(err);
            }
            cvar.notify_one();
            Ok(())
        }

        /// Cleanly signals shutdown, cancels any stalled I/O BEFORE joining the worker thread, and
        /// waits within `wait_timeout` for the High-IL helper process to exit.
        ///
        /// Returns `true` iff helper termination is confirmed (or `wait_timeout` is zero for
        /// non-blocking teardown).
        pub fn shutdown_and_wait(&self, wait_timeout: Duration) -> bool {
            let deadline = Instant::now() + wait_timeout;
            self.connected.store(false, Ordering::Release);
            {
                let (lock, cvar) = &*self.queue_state;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.request_shutdown();
                cvar.notify_one();
            }
            // Cancel any in-flight stalled pipe I/O BEFORE joining the worker so `join()` cannot
            // block on a hung server write.
            {
                let cancel_guard = self
                    .pipe_cancel_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let raw = *cancel_guard;
                if raw != 0 {
                    // SAFETY: `pipe_cancel_lock` serializes cancellation against handle close.
                    unsafe {
                        CancelIoEx(raw as HANDLE, ptr::null());
                    }
                }
            }
            if let Some(handle) = self
                .worker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let _ = handle.join();
            }
            if wait_timeout.is_zero() || self.server_pid == 0 {
                return true;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            wait_process_exit(self.server_pid, rem)
        }
    }

    fn wait_process_exit(pid: u32, timeout: Duration) -> bool {
        if pid == 0 {
            return true;
        }
        // SAFETY: Bounded synchronization wait on helper PID to confirm process exit.
        unsafe {
            let proc = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if proc.is_null() {
                // `ERROR_INVALID_PARAMETER` means the process already terminated.
                return io::Error::last_os_error().raw_os_error()
                    == Some(ERROR_INVALID_PARAMETER.cast_signed());
            }
            let ms = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
            let wait = WaitForSingleObject(proc, ms);
            CloseHandle(proc);
            wait == WAIT_OBJECT_0
        }
    }

    impl Drop for ElevatedPipeClient {
        fn drop(&mut self) {
            let _ = self.shutdown_and_wait(Duration::from_millis(200));
        }
    }

    fn run_client_worker(
        mut pipe: OverlappedPipe,
        queue_state: &(Mutex<ClientQueueState>, Condvar),
        connected: &AtomicBool,
        pipe_cancel_lock: &Mutex<isize>,
        helper_failed_count: &AtomicU64,
    ) {
        let mut wire_buf = Vec::with_capacity(64);
        let mut last_ping_at = Instant::now();
        let (lock, cvar) = queue_state;

        loop {
            let next_cmd = {
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                loop {
                    if let Some(cmd) = guard.pop_next() {
                        break Some(cmd);
                    }
                    if guard.shutdown {
                        break None;
                    }
                    // Periodically ping every 3 seconds when idle to keep health & failure counts fresh.
                    let (g, wait_res) = cvar
                        .wait_timeout(guard, Duration::from_secs(3))
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard = g;
                    if guard.shutdown {
                        break None;
                    }
                    if wait_res.timed_out()
                        && guard.is_empty()
                        && last_ping_at.elapsed() >= Duration::from_secs(3)
                    {
                        break Some(ElevatedCommand::Ping);
                    }
                }
            };

            let Some(cmd) = next_cmd else {
                // Send explicit Shutdown frame with bounded deadline before closing handle.
                if encode_command(&ElevatedCommand::Shutdown, &mut wire_buf).is_ok() {
                    let _ = pipe.write_all_timeout(&wire_buf, 300);
                }
                break;
            };

            if encode_command(&cmd, &mut wire_buf).is_err() {
                continue;
            }
            if pipe
                .write_all_timeout(&wire_buf, WORKER_WRITE_TIMEOUT_MS)
                .is_err()
            {
                connected.store(false, Ordering::Release);
                break;
            }
            if matches!(cmd, ElevatedCommand::Ping) {
                last_ping_at = Instant::now();
                let mut pong = [0u8; 9];
                if pipe
                    .read_exact_timeout(&mut pong, WORKER_WRITE_TIMEOUT_MS)
                    .is_err()
                    || pong[0] != PING_ACK_BYTE
                {
                    connected.store(false, Ordering::Release);
                    break;
                }
                let failed = u64::from_le_bytes([
                    pong[1], pong[2], pong[3], pong[4], pong[5], pong[6], pong[7], pong[8],
                ]);
                helper_failed_count.store(failed, Ordering::Relaxed);
            }
            if matches!(cmd, ElevatedCommand::Shutdown) {
                break;
            }
        }

        // Clear cancel slot under mutex BEFORE dropping `pipe` so `CancelIoEx` never touches a
        // closed handle.
        {
            let mut cancel_guard = pipe_cancel_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *cancel_guard = 0;
        }
        drop(pipe);
        connected.store(false, Ordering::Release);
    }

    /// Entry point for `%ProgramData%\Unbezel\elevated\unbezel-helper.exe --elevated-input-helper`
    /// running at High IL.
    #[allow(clippy::too_many_lines)]
    pub fn run_elevated_input_helper() -> i32 {
        // Match the GUI process's Per-Monitor DPI V2 coordinate space so absolute virtual-desktop
        // mouse injection is never DPI-virtualized on scaled Windows monitors.
        // SAFETY: Standard Win32 DPI awareness configuration called once at helper process startup.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }

        let helper_err_path = helper_error_file_path();
        let _ = std::fs::remove_file(&helper_err_path);

        if !is_process_elevated() {
            write_diag_error_file(&helper_err_path, "helper process is not elevated");
            return 2;
        }
        let sid = match current_user_sid() {
            Ok(s) => s,
            Err(e) => {
                write_diag_error_file(&helper_err_path, &format!("current_user_sid: {e}"));
                return 3;
            }
        };
        let pipe_name = pipe_name_for_sid(&sid);
        let pipe_w = to_wide_nul(&pipe_name);
        let sddl_w = to_wide_nul(&pipe_sddl_for_sid(&sid));

        // SAFETY: Creates a per-user SDDL-restricted local-only overlapped Named Pipe.
        let raw_pipe = unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &raw mut sd,
                ptr::null_mut(),
            ) == 0
                || sd.is_null()
            {
                write_diag_error_file(
                    &helper_err_path,
                    &format!("ConvertStringSecurityDescriptor failed: {}", io::Error::last_os_error()),
                );
                return 5;
            }
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let h = CreateNamedPipeW(
                pipe_w.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                8192,
                8192,
                0,
                &raw const sa,
            );
            let pipe_err = if h == INVALID_HANDLE_VALUE || h.is_null() {
                Some(io::Error::last_os_error())
            } else {
                None
            };
            LocalFree(sd);
            if let Some(err) = pipe_err {
                write_diag_error_file(&helper_err_path, &format!("CreateNamedPipeW failed: {err}"));
            }
            h
        };
        if raw_pipe == INVALID_HANDLE_VALUE || raw_pipe.is_null() {
            return 6;
        }

        let Ok(mut pipe) = OverlappedPipe::new(raw_pipe) else {
            write_diag_error_file(&helper_err_path, "OverlappedPipe::new failed");
            return 6;
        };

        // Bounded 20s wait for client connection via overlapped `ConnectNamedPipe`.
        let conn_ok = unsafe {
            ResetEvent(pipe.event);
            let mut ov: OVERLAPPED = std::mem::zeroed();
            ov.hEvent = pipe.event;
            let ok = ConnectNamedPipe(pipe.handle, &raw mut ov);
            if ok != 0 {
                true
            } else {
                match io::Error::last_os_error().raw_os_error() {
                    Some(c) if c == ERROR_PIPE_CONNECTED.cast_signed() => true,
                    Some(c) if c == ERROR_IO_PENDING.cast_signed() => {
                        let wait = WaitForSingleObject(pipe.event, 20_000);
                        if wait == WAIT_OBJECT_0 {
                            let mut ignored = 0u32;
                            GetOverlappedResult(pipe.handle, &raw const ov, &raw mut ignored, 0)
                                != 0
                        } else {
                            CancelIoEx(pipe.handle, &raw const ov);
                            // Wait synchronously for cancellation/completion BEFORE leaving scope
                            // so Windows never accesses the stack-allocated `OVERLAPPED` after return.
                            let mut ignored = 0u32;
                            if GetOverlappedResult(pipe.handle, &raw const ov, &raw mut ignored, 1)
                                != 0
                            {
                                DisconnectNamedPipe(pipe.handle);
                            }
                            false
                        }
                    }
                    _ => false,
                }
            }
        };
        if !conn_ok {
            return 7;
        }

        // Security gate 1: verify client PID matches the Admin-recorded canonical `unbezel-app.exe`
        // executable path stored in Admin-only `<SystemDrive>\ProgramData\Unbezel\elevated\client-install.json`.
        let Some(install_record) = read_protected_install_record() else {
            write_diag_error_file(&helper_err_path, "missing or unreadable client-install.json");
            unsafe {
                DisconnectNamedPipe(pipe.handle);
            }
            return 8;
        };
        let mut client_pid = 0u32;
        // SAFETY: Queries client PID of the connected Named Pipe handle.
        let pid_ok = unsafe { GetNamedPipeClientProcessId(pipe.handle, &raw mut client_pid) != 0 };
        let client_path = if pid_ok {
            query_process_image_path(client_pid)
        } else {
            None
        };
        let client_is_authorized = client_path
            .as_ref()
            .is_some_and(|p| same_executable_path(p, Path::new(&install_record.client_exe_path)));
        if !client_is_authorized {
            write_diag_error_file(
                &helper_err_path,
                &format!(
                    "unauthorized client pid={client_pid} path={:?} expected={}",
                    client_path, install_record.client_exe_path
                ),
            );
            // SAFETY: Disconnect unauthorized client before handle drops.
            unsafe {
                DisconnectNamedPipe(pipe.handle);
            }
            return 8;
        }

        // Security gate 2: verify 32-byte single-use session nonce + PID + TTL with deadline.
        let mut hs = [0u8; 5 + HANDSHAKE_NONCE_LEN];
        if pipe
            .read_exact_timeout(&mut hs, HANDSHAKE_IO_TIMEOUT_MS)
            .is_err()
            || hs[0..4] != HANDSHAKE_MAGIC
            || hs[4] != HANDSHAKE_VERSION
        {
            write_diag_error_file(&helper_err_path, "handshake frame read/magic/version failed");
            return 9;
        }
        let sess_path = session_file_path(&sid);
        let sess_raw = std::fs::read_to_string(&sess_path).ok();
        let _ = std::fs::remove_file(&sess_path);
        let Some(sess) = sess_raw.and_then(|s| serde_json::from_str::<ElevatedSessionFile>(&s).ok())
        else {
            write_diag_error_file(
                &helper_err_path,
                &format!("session file missing/invalid at {}", sess_path.display()),
            );
            return 10;
        };
        let Some(expected_nonce) = hex_decode_32(&sess.nonce_hex) else {
            write_diag_error_file(&helper_err_path, "invalid session nonce hex");
            return 11;
        };
        let mut provided_nonce = [0u8; 32];
        provided_nonce.copy_from_slice(&hs[5..]);
        let age_ms = now_epoch_ms().saturating_sub(sess.created_epoch_ms);
        if sess.client_pid != client_pid
            || age_ms > SESSION_NONCE_TTL_MS
            || !constant_time_eq_32(&expected_nonce, &provided_nonce)
        {
            write_diag_error_file(
                &helper_err_path,
                &format!(
                    "nonce/pid/ttl mismatch (sess_pid={} client_pid={client_pid} age_ms={age_ms})",
                    sess.client_pid
                ),
            );
            return 12;
        }

        // Ack includes the helper's exact application version so stale protected copies are detected
        // across normal per-user GUI updates.
        let ver_bytes = HELPER_APP_VERSION.as_bytes();
        let ver_len = ver_bytes.len().min(64);
        let mut ack = Vec::with_capacity(2 + ver_len);
        ack.push(HANDSHAKE_ACK_OK);
        ack.push(ver_len as u8);
        ack.extend_from_slice(&ver_bytes[..ver_len]);
        if pipe
            .write_all_timeout(&ack, HANDSHAKE_IO_TIMEOUT_MS)
            .is_err()
        {
            return 13;
        }

        // Watch parent GUI process: on parent exit, cancel pipe I/O cleanly so the command loop
        // always runs `release_all_held()` before terminating (never leaving stuck modifiers/buttons!).
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let server_pipe_cancel = Arc::new(Mutex::new(pipe.raw_handle_isize()));
        {
            let flag = Arc::clone(&shutdown_requested);
            let cancel_slot = Arc::clone(&server_pipe_cancel);
            std::thread::spawn(move || {
                // SAFETY: Waits for parent GUI process exit, then cancels server pipe I/O cleanly.
                unsafe {
                    let proc = OpenProcess(PROCESS_SYNCHRONIZE, 0, client_pid);
                    if !proc.is_null() {
                        WaitForSingleObject(proc, u32::MAX);
                        CloseHandle(proc);
                        flag.store(true, Ordering::Release);
                        let guard = cancel_slot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if *guard != 0 {
                            CancelIoEx(*guard as HANDLE, ptr::null());
                        }
                        drop(guard);
                        // Grace period so main thread always completes `release_all_held()`.
                        std::thread::sleep(Duration::from_millis(1500));
                        std::process::exit(0);
                    }
                }
            });
        }

        let mut held_keys: Vec<(u16, bool)> = Vec::with_capacity(16);
        let mut held_buttons: Vec<u8> = Vec::with_capacity(8);
        let mut failed_inputs: u64 = 0;
        let mut desktop_sync = InputDesktopSync::new();

        loop {
            if shutdown_requested.load(Ordering::Acquire) {
                break;
            }
            let cmd = {
                let mut reader = TimeoutReader {
                    pipe: &mut pipe,
                    timeout_ms: u32::MAX,
                };
                match read_command(&mut reader) {
                    Ok(c) => c,
                    Err(_) => break,
                }
            };
            // Keep the helper thread attached to the live active input desktop (including
            // Windows Lock Screen / UAC `Winlogon` Secure Desktop when running elevated/SYSTEM).
            if !matches!(cmd, ElevatedCommand::Ping | ElevatedCommand::Shutdown) {
                desktop_sync.sync_to_active_input_desktop();
            }
            match cmd {
                ElevatedCommand::MoveDelta { dx, dy } => {
                    failed_inputs =
                        failed_inputs.saturating_add(send_mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE));
                }
                ElevatedCommand::WarpAbsolute { norm_x, norm_y } => {
                    failed_inputs = failed_inputs.saturating_add(send_mouse_input(
                        norm_x,
                        norm_y,
                        0,
                        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    ));
                }
                ElevatedCommand::Scroll { dx_wheel, dy_wheel } => {
                    if dy_wheel != 0 {
                        failed_inputs = failed_inputs.saturating_add(send_mouse_input(
                            0,
                            0,
                            dy_wheel as u32,
                            MOUSEEVENTF_WHEEL,
                        ));
                    }
                    if dx_wheel != 0 {
                        failed_inputs = failed_inputs.saturating_add(send_mouse_input(
                            0,
                            0,
                            dx_wheel as u32,
                            MOUSEEVENTF_HWHEEL,
                        ));
                    }
                }
                ElevatedCommand::Key {
                    vk,
                    extended,
                    key_up,
                } => {
                    let failed = send_key_vk(vk, extended, key_up);
                    failed_inputs = failed_inputs.saturating_add(failed);
                    // Only mutate held tracking after confirmed SendInput success so failed
                    // releases stay tracked and get retried by ReleaseAll / watchdog cleanup.
                    if failed == 0 {
                        if key_up {
                            held_keys.retain(|&(k, ext)| !(k == vk && ext == extended));
                        } else if !held_keys.contains(&(vk, extended)) {
                            held_keys.push((vk, extended));
                        }
                    }
                }
                ElevatedCommand::MouseButton {
                    button_code,
                    button_up,
                } => {
                    let failed = send_button_code(button_code, button_up);
                    failed_inputs = failed_inputs.saturating_add(failed);
                    if failed == 0 {
                        if button_up {
                            held_buttons.retain(|&b| b != button_code);
                        } else if !held_buttons.contains(&button_code) {
                            held_buttons.push(button_code);
                        }
                    }
                }
                ElevatedCommand::TypeUnicode { utf16_units } => {
                    failed_inputs =
                        failed_inputs.saturating_add(send_unicode_units(&utf16_units));
                }
                ElevatedCommand::ReleaseAll => {
                    failed_inputs = failed_inputs
                        .saturating_add(release_all_held(&mut held_keys, &mut held_buttons));
                }
                ElevatedCommand::Ping => {
                    let mut reply = [0u8; 9];
                    reply[0] = PING_ACK_BYTE;
                    reply[1..9].copy_from_slice(&failed_inputs.to_le_bytes());
                    if pipe
                        .write_all_timeout(&reply, WORKER_WRITE_TIMEOUT_MS)
                        .is_err()
                    {
                        break;
                    }
                }
                ElevatedCommand::Shutdown => {
                    break;
                }
                ElevatedCommand::SendSas => {
                    // Release any held modifiers before invoking SAS so no key sticks across
                    // the desktop transition into the Windows Security / Lock screen.
                    failed_inputs = failed_inputs
                        .saturating_add(release_all_held(&mut held_keys, &mut held_buttons));
                    if !invoke_send_sas_local() {
                        failed_inputs = failed_inputs.saturating_add(1);
                    }
                }
            }
        }

        {
            let mut cancel_guard = server_pipe_cancel
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *cancel_guard = 0;
        }
        let _ = release_all_held(&mut held_keys, &mut held_buttons);
        // SAFETY: Clean disconnect before overlapped pipe handle drops.
        unsafe {
            DisconnectNamedPipe(pipe.handle);
        }
        0
    }

    fn send_mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: u32) -> u64 {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        // SAFETY: Valid single `INPUT` struct passed to Win32 `SendInput`.
        let sent = unsafe { SendInput(1, &raw const input, size_of::<INPUT>() as i32) };
        u64::from(sent == 0)
    }

    fn send_key_vk(vk: u16, extended: bool, key_up: bool) -> u64 {
        let mut flags = if extended { KEYEVENTF_EXTENDEDKEY } else { 0 };
        if key_up {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        // SAFETY: Valid single `INPUT` struct passed to Win32 `SendInput`.
        let sent = unsafe { SendInput(1, &raw const input, size_of::<INPUT>() as i32) };
        u64::from(sent == 0)
    }

    fn send_button_code(button_code: u8, button_up: bool) -> u64 {
        let (flags, data) = match (button_code, button_up) {
            (0, false) => (MOUSEEVENTF_LEFTDOWN, 0),
            (0, true) => (MOUSEEVENTF_LEFTUP, 0),
            (1, false) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (1, true) => (MOUSEEVENTF_RIGHTUP, 0),
            (2, false) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (2, true) => (MOUSEEVENTF_MIDDLEUP, 0),
            (3, false) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON1)),
            (3, true) => (MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
            (4, false) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON2)),
            (4, true) => (MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
            _ => return 0,
        };
        send_mouse_input(0, 0, data, flags)
    }

    fn send_unicode_units(units: &[u16]) -> u64 {
        if units.is_empty() {
            return 0;
        }
        let mut inputs = Vec::with_capacity(units.len() * 2);
        for &unit in units {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0,
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0,
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        // SAFETY: Valid contiguous slice of `INPUT` structs passed to Win32 `SendInput`.
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            )
        };
        u64::from((sent as usize) < inputs.len())
    }

    fn release_all_held(held_keys: &mut Vec<(u16, bool)>, held_buttons: &mut Vec<u8>) -> u64 {
        release_held_with_retries(
            held_keys,
            held_buttons,
            3,
            |vk, ext| send_key_vk(vk, ext, true),
            |btn| send_button_code(btn, true),
            || std::thread::sleep(Duration::from_millis(12)),
        )
    }

    /// Tracks and switches the calling thread onto the active Windows input desktop (`Default`
    /// vs `Winlogon` UAC / Lock Screen Secure Desktop) with leak-free `HDESK` cleanup.
    struct InputDesktopSync {
        attached_hdesk: Option<windows::Win32::System::StationsAndDesktops::HDESK>,
        last_name: Vec<u16>,
    }

    impl InputDesktopSync {
        fn new() -> Self {
            Self {
                attached_hdesk: None,
                last_name: Vec::new(),
            }
        }

        fn sync_to_active_input_desktop(&mut self) {
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::System::StationsAndDesktops::{
                CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
                GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
            };

            // DESKTOP_READOBJECTS | DESKTOP_CREATEWINDOW | DESKTOP_HOOKCONTROL |
            // DESKTOP_WRITEOBJECTS | DESKTOP_SWITCHDESKTOP
            const DESKTOP_RW_SWITCH: u32 = 0x0001 | 0x0002 | 0x0008 | 0x0080 | 0x0100;

            // SAFETY: Win32 `OpenInputDesktop` returns an owned `HDESK` or error if denied.
            let Ok(hdesk) = (unsafe {
                OpenInputDesktop(
                    DESKTOP_CONTROL_FLAGS(0),
                    false,
                    DESKTOP_ACCESS_FLAGS(DESKTOP_RW_SWITCH),
                )
            }) else {
                return;
            };

            let mut name_buf = [0u16; 128];
            let mut needed = 0u32;
            let name_slice = {
                // SAFETY: `hdesk` is a valid desktop handle and `name_buf` is valid writable memory.
                let ok = unsafe {
                    GetUserObjectInformationW(
                        HANDLE(hdesk.0),
                        UOI_NAME,
                        Some(name_buf.as_mut_ptr().cast()),
                        (name_buf.len() * size_of::<u16>()) as u32,
                        Some(&raw mut needed),
                    )
                };
                if ok.is_ok() {
                    let units = (needed as usize / size_of::<u16>()).min(name_buf.len());
                    &name_buf[..units]
                } else {
                    &[][..]
                }
            };

            if !name_slice.is_empty() && name_slice == self.last_name.as_slice() {
                // Already attached to this desktop; close the transient probe handle.
                // SAFETY: `hdesk` was opened above and is not attached to this thread.
                let _ = unsafe { CloseDesktop(hdesk) };
                return;
            }

            // SAFETY: Attaches the elevated helper thread to the newly active input desktop.
            if unsafe { SetThreadDesktop(hdesk) }.is_ok() {
                if let Some(prev) = self.attached_hdesk.replace(hdesk) {
                    // SAFETY: `prev` is no longer the thread's active desktop after SetThreadDesktop.
                    let _ = unsafe { CloseDesktop(prev) };
                }
                self.last_name.clear();
                self.last_name.extend_from_slice(name_slice);
            } else {
                // SAFETY: `hdesk` was not attached; close immediately.
                let _ = unsafe { CloseDesktop(hdesk) };
            }
        }
    }

    impl Drop for InputDesktopSync {
        fn drop(&mut self) {
            if let Some(hdesk) = self.attached_hdesk.take() {
                // SAFETY: Best-effort cleanup of the last opened desktop handle on thread exit.
                let _ = unsafe { windows::Win32::System::StationsAndDesktops::CloseDesktop(hdesk) };
            }
        }
    }

    /// Dynamically loads `sas.dll` and invokes `SendSAS(FALSE)` to simulate `Ctrl+Alt+Del`.
    ///
    /// Returns `true` when `sas.dll!SendSAS` was resolved and invoked. Note that Windows enforces
    /// `SoftwareSASGeneration` policy (and SYSTEM/uiAccess privilege) inside `SendSAS`.
    pub fn invoke_send_sas_local() -> bool {
        let mut dll_wide: Vec<u16> = "sas.dll\0".encode_utf16().collect();
        // SAFETY: Null-terminated UTF-16 system DLL name.
        let module = unsafe { LoadLibraryW(dll_wide.as_mut_ptr()) };
        if module.is_null() {
            return false;
        }
        // SAFETY: `module` is a live `HMODULE` and symbol name is null-terminated ASCII.
        let proc = unsafe { GetProcAddress(module, c"SendSAS".as_ptr().cast()) };
        let called = if let Some(func) = proc {
            // SAFETY: Standard Win32 `VOID WINAPI SendSAS(BOOL AsUser)` signature from `sas.h`.
            let send_sas: unsafe extern "system" fn(i32) = unsafe { std::mem::transmute(func) };
            // SAFETY: `AsUser = FALSE (0)` is the canonical service / elevated helper flag.
            unsafe { send_sas(0) };
            true
        } else {
            false
        };
        // SAFETY: Releases reference acquired by `LoadLibraryW` above.
        unsafe {
            FreeLibrary(module);
        }
        called
    }
}

#[cfg(target_os = "windows")]
pub use imp::{
    ConnectElevatedError, ElevatedPipeClient, current_user_sid, invoke_send_sas_local,
    is_process_elevated, is_scheduled_task_installed, protected_helper_dir,
    protected_helper_exe_path, run_elevated_input_helper, run_remove_elevated_helper_cli,
    run_setup_elevated_helper_cli, trigger_remove_scheduled_task_uac,
    trigger_setup_scheduled_task_uac,
};

/// Cross-platform pure queue/coalescing state machine for the Windows elevated pipe client so
/// overflow, 128px displacement capping, direction-reversal preservation, and shutdown priority
/// are unit-tested on all host platforms.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug)]
pub(crate) struct ClientQueueState {
    pub(crate) pending_move: Option<(i32, i32)>,
    pub(crate) queue: std::collections::VecDeque<ElevatedCommand>,
    pub(crate) shutdown: bool,
}

#[cfg(any(target_os = "windows", test))]
impl ClientQueueState {
    pub(crate) fn new() -> Self {
        Self {
            pending_move: None,
            queue: std::collections::VecDeque::with_capacity(64),
            shutdown: false,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queue.is_empty() && self.pending_move.is_none()
    }

    pub(crate) fn request_shutdown(&mut self) {
        self.shutdown = true;
        self.queue.clear();
        self.pending_move = None;
    }

    fn push_checked(&mut self, cmd: ElevatedCommand) -> Result<(), String> {
        if self.queue.len() >= MAX_CLIENT_QUEUE_LEN {
            self.request_shutdown();
            return Err("elevated helper queue overflow (stalled helper detached)".to_owned());
        }
        self.queue.push_back(cmd);
        Ok(())
    }

    pub(crate) fn enqueue(&mut self, cmd: &ElevatedCommand) -> Result<(), String> {
        if self.shutdown {
            return Err("elevated helper pipe shutting down".to_owned());
        }
        match cmd {
            ElevatedCommand::MoveDelta { dx, dy } => {
                if let Some((px, py)) = self.pending_move {
                    let same_dir = i64::from(px) * i64::from(*dx) >= 0
                        && i64::from(py) * i64::from(*dy) >= 0;
                    let nx = px.saturating_add(*dx);
                    let ny = py.saturating_add(*dy);
                    let within_cap =
                        nx.abs() <= MAX_COALESCED_DELTA_PX && ny.abs() <= MAX_COALESCED_DELTA_PX;
                    if same_dir && within_cap {
                        self.pending_move = Some((nx, ny));
                        return Ok(());
                    }
                    self.pending_move = None;
                    self.push_checked(ElevatedCommand::MoveDelta { dx: px, dy: py })?;
                }
                self.pending_move = Some((*dx, *dy));
                Ok(())
            }
            ElevatedCommand::WarpAbsolute { norm_x, norm_y } => {
                if let Some((px, py)) = self.pending_move.take() {
                    self.push_checked(ElevatedCommand::MoveDelta { dx: px, dy: py })?;
                }
                // Consecutive absolute cursor updates with no intervening click/key/scroll can be
                // superseded in place so high-polling-rate mice never overflow the helper queue.
                if let Some(ElevatedCommand::WarpAbsolute {
                    norm_x: prev_x,
                    norm_y: prev_y,
                }) = self.queue.back_mut()
                {
                    *prev_x = *norm_x;
                    *prev_y = *norm_y;
                    return Ok(());
                }
                self.push_checked(ElevatedCommand::WarpAbsolute {
                    norm_x: *norm_x,
                    norm_y: *norm_y,
                })
            }
            other => {
                if let Some((px, py)) = self.pending_move.take() {
                    self.push_checked(ElevatedCommand::MoveDelta { dx: px, dy: py })?;
                }
                self.push_checked(other.clone())
            }
        }
    }

    /// Pops the next command to transmit. Shutdown always takes priority over queued inputs so
    /// stale commands are never replayed during teardown.
    pub(crate) fn pop_next(&mut self) -> Option<ElevatedCommand> {
        if self.shutdown {
            self.queue.clear();
            self.pending_move = None;
            return None;
        }
        if let Some(cmd) = self.queue.pop_front() {
            return Some(cmd);
        }
        self.pending_move
            .take()
            .map(|(dx, dy)| ElevatedCommand::MoveDelta { dx, dy })
    }
}

/// Retries releasing held keys and mouse buttons across bounded attempts, retaining any item whose
/// release failed so callers never silently drop stuck keys, and returning the cumulative failure count.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn release_held_with_retries<FK, FB, FS>(
    held_keys: &mut Vec<(u16, bool)>,
    held_buttons: &mut Vec<u8>,
    max_attempts: usize,
    mut release_key: FK,
    mut release_button: FB,
    mut between_attempts: FS,
) -> u64
where
    FK: FnMut(u16, bool) -> u64,
    FB: FnMut(u8) -> u64,
    FS: FnMut(),
{
    let attempts = max_attempts.max(1);
    let mut total_failures = 0u64;
    for attempt in 0..attempts {
        if held_keys.is_empty() && held_buttons.is_empty() {
            break;
        }
        let mut remaining_keys = Vec::new();
        for (vk, extended) in held_keys.drain(..) {
            let failed = release_key(vk, extended);
            if failed != 0 {
                total_failures = total_failures.saturating_add(failed);
                remaining_keys.push((vk, extended));
            }
        }
        *held_keys = remaining_keys;

        let mut remaining_buttons = Vec::new();
        for btn in held_buttons.drain(..) {
            let failed = release_button(btn);
            if failed != 0 {
                total_failures = total_failures.saturating_add(failed);
                remaining_buttons.push(btn);
            }
        }
        *held_buttons = remaining_buttons;

        if (!held_keys.is_empty() || !held_buttons.is_empty()) && attempt + 1 < attempts {
            between_attempts();
        }
    }
    total_failures
}

/// Converts a virtual-desktop-local pixel coordinate `px` within `[0, dim - 1]` to the Win32
/// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` normalized integer `[0, 65535]`.
///
/// Targets the exact center of each pixel bucket (`(pixel + 0.5) * 65536 / dim`) so every integer
/// pixel round-trips with zero off-by-one error under Windows' `(norm * dim) >> 16` mapping.
pub fn pixel_to_win_abs_norm(px: f64, dim: u32) -> i32 {
    let dim_u = dim.max(1);
    let max_px = f64::from(dim_u.saturating_sub(1));
    let pixel = if px.is_finite() {
        px.clamp(0.0, max_px).round()
    } else {
        0.0
    };
    (((pixel + 0.5) * 65536.0) / f64::from(dim_u))
        .floor()
        .clamp(0.0, 65535.0) as i32
}

/// Deterministic floating-point cursor tracker for Windows absolute mouse injection.
///
/// Mirrors sender-side `DeskEngine` clamping (`0..=width-1`, `0..=height-1`) and converts each
/// accumulated position to Win32 absolute virtual-desktop coordinates, bypassing Windows Enhance
/// Pointer Precision acceleration and pointer-speed scaling so the visible Windows cursor never
/// drifts from the sender's virtual cursor across screen crossings.
#[derive(Debug, Clone)]
pub struct WinAbsoluteCursor {
    width: u32,
    height: u32,
    cursor_x: f64,
    cursor_y: f64,
    initialized: bool,
}

impl WinAbsoluteCursor {
    pub fn new(width: u32, height: u32) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        Self {
            width,
            height,
            cursor_x: f64::from(width.saturating_sub(1)) * 0.5,
            cursor_y: f64::from(height.saturating_sub(1)) * 0.5,
            initialized: false,
        }
    }

    pub fn update_bounds(&mut self, width: u32, height: u32) {
        self.width = width.max(1);
        self.height = height.max(1);
        let max_x = f64::from(self.width.saturating_sub(1));
        let max_y = f64::from(self.height.saturating_sub(1));
        self.cursor_x = self.cursor_x.clamp(0.0, max_x);
        self.cursor_y = self.cursor_y.clamp(0.0, max_y);
    }

    /// Marks the cached position stale (e.g. on `release_all` / focus leave) so any later
    /// standalone `move_delta` without a preceding `warp` resyncs from the real OS cursor.
    pub fn invalidate(&mut self) {
        self.initialized = false;
    }

    pub fn position(&self) -> (f64, f64) {
        (self.cursor_x, self.cursor_y)
    }

    pub fn warp(&mut self, x_px: f32, y_px: f32) -> Option<(i32, i32)> {
        if !x_px.is_finite() || !y_px.is_finite() {
            return None;
        }
        let max_x = f64::from(self.width.saturating_sub(1));
        let max_y = f64::from(self.height.saturating_sub(1));
        self.cursor_x = f64::from(x_px).clamp(0.0, max_x);
        self.cursor_y = f64::from(y_px).clamp(0.0, max_y);
        self.initialized = true;
        Some((
            pixel_to_win_abs_norm(self.cursor_x, self.width),
            pixel_to_win_abs_norm(self.cursor_y, self.height),
        ))
    }

    pub fn move_delta(
        &mut self,
        dx: f32,
        dy: f32,
        fallback_pos: impl FnOnce() -> (f32, f32),
    ) -> Option<(i32, i32)> {
        if !dx.is_finite() || !dy.is_finite() {
            return None;
        }
        let max_x = f64::from(self.width.saturating_sub(1));
        let max_y = f64::from(self.height.saturating_sub(1));
        if !self.initialized {
            let (fx, fy) = fallback_pos();
            if fx.is_finite() && fy.is_finite() {
                self.cursor_x = f64::from(fx).clamp(0.0, max_x);
                self.cursor_y = f64::from(fy).clamp(0.0, max_y);
            }
            self.initialized = true;
        }
        self.cursor_x = (self.cursor_x + f64::from(dx)).clamp(0.0, max_x);
        self.cursor_y = (self.cursor_y + f64::from(dy)).clamp(0.0, max_y);
        Some((
            pixel_to_win_abs_norm(self.cursor_x, self.width),
            pixel_to_win_abs_norm(self.cursor_y, self.height),
        ))
    }
}

/// Cross-platform pure state transition for Windows `WH_MOUSE_LL` anchor settling so it is
/// thoroughly unit-tested on all platforms (including macOS CI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorSettleDecision {
    /// Hardware cursor is not yet settled near the anchor; suppress delta and re-pin cursor.
    SuppressAndRepin,
    /// Anchor settled (or already settled); emit `(dx, dy)` relative to anchor.
    EmitDelta { dx: i32, dy: i32 },
}

/// Evaluates whether a raw `WH_MOUSE_LL` coordinate while locked should be suppressed as a pre-warp
/// stale edge event or emitted as a genuine relative delta.
pub fn evaluate_win_anchor_settle(
    awaiting_anchor: &mut bool,
    cursor_at_anchor: bool,
    raw_x: i32,
    raw_y: i32,
    anchor_x: i32,
    anchor_y: i32,
    settle_radius: i32,
) -> AnchorSettleDecision {
    if *awaiting_anchor {
        if !cursor_at_anchor
            || (raw_x - anchor_x).abs() > settle_radius
            || (raw_y - anchor_y).abs() > settle_radius
        {
            return AnchorSettleDecision::SuppressAndRepin;
        }
        *awaiting_anchor = false;
    }
    AnchorSettleDecision::EmitDelta {
        dx: raw_x - anchor_x,
        dy: raw_y - anchor_y,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn elevated_command_roundtrip_preserves_all_variants() {
        let samples = vec![
            ElevatedCommand::MoveDelta { dx: -17, dy: 42 },
            ElevatedCommand::WarpAbsolute {
                norm_x: 32768,
                norm_y: 65535,
            },
            ElevatedCommand::Scroll {
                dx_wheel: -120,
                dy_wheel: 240,
            },
            ElevatedCommand::Key {
                vk: 0x41,
                extended: true,
                key_up: false,
            },
            ElevatedCommand::MouseButton {
                button_code: 3,
                button_up: true,
            },
            ElevatedCommand::TypeUnicode {
                utf16_units: "你好 Unbezel 🚀".encode_utf16().collect(),
            },
            ElevatedCommand::ReleaseAll,
            ElevatedCommand::Ping,
            ElevatedCommand::Shutdown,
            ElevatedCommand::SendSas,
        ];

        let mut wire = Vec::new();
        let mut frame = Vec::new();
        for cmd in &samples {
            encode_command(cmd, &mut frame).expect("encode command");
            wire.extend_from_slice(&frame);
        }

        let mut cursor = Cursor::new(wire);
        for expected in samples {
            let decoded = read_command(&mut cursor).expect("decode command");
            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn encode_command_rejects_oversized_unicode_instead_of_truncating() {
        let mut buf = Vec::new();
        let oversized = ElevatedCommand::TypeUnicode {
            utf16_units: vec![0x0041; MAX_TYPE_UTF16_UNITS + 1],
        };
        assert!(encode_command(&oversized, &mut buf).is_err());
    }

    #[test]
    fn split_utf16_chunks_never_splits_surrogate_pairs() {
        // '🚀' encodes to 2 UTF-16 code units (surrogate pair). With cap=3 and "a🚀b":
        // "a🚀" is 3 units (valid), "b" is 1 unit. With cap=2 and "a🚀":
        // "a" must flush first (1 unit), then "🚀" (2 units) stays intact!
        let chunks = split_utf16_chunks("a🚀b🚀", 2);
        assert_eq!(chunks.len(), 4);
        assert_eq!(String::from_utf16(&chunks[0]).unwrap(), "a");
        assert_eq!(String::from_utf16(&chunks[1]).unwrap(), "🚀");
        assert_eq!(String::from_utf16(&chunks[2]).unwrap(), "b");
        assert_eq!(String::from_utf16(&chunks[3]).unwrap(), "🚀");

        let long_text = "你好🚀".repeat(1500); // 6000 UTF-16 units
        let long_chunks = split_utf16_chunks(&long_text, DEFAULT_TYPE_CHUNK_UTF16_UNITS);
        assert!(long_chunks.len() >= 3);
        let mut rebuilt = String::new();
        for c in &long_chunks {
            assert!(c.len() <= DEFAULT_TYPE_CHUNK_UTF16_UNITS);
            rebuilt.push_str(&String::from_utf16(c).expect("valid UTF-16 chunk"));
        }
        assert_eq!(rebuilt, long_text);
    }

    #[test]
    fn sid_validation_and_per_sid_names_isolate_accounts() {
        assert!(is_valid_windows_sid("S-1-5-21-3623811015-3361044348-30300820-1013"));
        assert!(!is_valid_windows_sid("S-1-5-21-1000'; Remove-Item"));
        assert!(!is_valid_windows_sid("not-a-sid"));
        assert!(!is_valid_windows_sid("S-1-5"));

        let t1 = task_name_for_sid("S-1-5-21-1000-1001");
        let t2 = task_name_for_sid("S-1-5-21-1000-1002");
        assert_ne!(t1, t2);
        assert!(t1.starts_with(ELEVATED_TASK_PREFIX));
    }

    #[test]
    fn scheduled_task_xml_escapes_special_chars_and_sets_highest_runlevel() {
        let xml = build_scheduled_task_xml(
            "S-1-5-21-1000",
            r"C:\ProgramData\Unbezel\elevated\unbezel-helper.exe",
        );
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<Arguments>--elevated-input-helper</Arguments>"));
        assert!(xml.contains(r"C:\ProgramData\Unbezel\elevated\unbezel-helper.exe"));
        assert_eq!(
            task_sddl_for_sid("S-1-5-21-1000"),
            "D:(A;;FA;;;BA)(A;;FA;;;SY)(A;;GRGX;;;S-1-5-21-1000)"
        );
        assert_eq!(
            pipe_sddl_for_sid("S-1-5-21-1000"),
            "D:(A;;GRGW;;;S-1-5-21-1000)S:(ML;;NW;;;ME)"
        );
        assert!(pipe_name_for_sid("S-1-5-21-1000").starts_with(r"\\.\pipe\unbezel-elevated-input-"));
    }

    #[test]
    fn base64_and_powershell_utf16le_encoding_match_rfc4648() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
        // "AB" in UTF-16LE is [0x41, 0x00, 0x42, 0x00] -> Base64 "QQBCAA=="
        assert_eq!(encode_powershell_utf16le_base64("AB"), "QQBCAA==");
    }

    #[test]
    fn win_anchor_settle_suppresses_stale_edge_jump_then_emits_deltas() {
        let mut awaiting = true;
        // Stale event from right edge (2559, 500) before SetCursorPos settles at center (1280, 720):
        assert_eq!(
            evaluate_win_anchor_settle(&mut awaiting, false, 2559, 500, 1280, 720, 180),
            AnchorSettleDecision::SuppressAndRepin
        );
        assert!(awaiting);
        // Even if cursor is at anchor, a stale queued event outside settle_radius is suppressed:
        assert_eq!(
            evaluate_win_anchor_settle(&mut awaiting, true, 2559, 500, 1280, 720, 180),
            AnchorSettleDecision::SuppressAndRepin
        );
        assert!(awaiting);
        // Once cursor is at anchor AND raw event is near anchor, settle clears and delta emits:
        assert_eq!(
            evaluate_win_anchor_settle(&mut awaiting, true, 1286, 718, 1280, 720, 180),
            AnchorSettleDecision::EmitDelta { dx: 6, dy: -2 }
        );
        assert!(!awaiting);
        // Subsequent large fast flicks after settling emit normally without suppression:
        assert_eq!(
            evaluate_win_anchor_settle(&mut awaiting, false, 1600, 720, 1280, 720, 180),
            AnchorSettleDecision::EmitDelta { dx: 320, dy: 0 }
        );
    }

    #[test]
    fn client_queue_enforces_128px_coalescing_cap_overflow_and_shutdown_priority() {
        let mut q = ClientQueueState::new();
        assert!(q.is_empty());
        // Same-direction moves coalesce up to 128px and split when exceeding 128px.
        q.enqueue(&ElevatedCommand::MoveDelta { dx: 80, dy: 0 }).unwrap();
        assert!(!q.is_empty());
        q.enqueue(&ElevatedCommand::MoveDelta { dx: 40, dy: 0 }).unwrap();
        q.enqueue(&ElevatedCommand::MoveDelta { dx: 20, dy: 0 }).unwrap();
        assert_eq!(q.pop_next(), Some(ElevatedCommand::MoveDelta { dx: 120, dy: 0 }));
        assert_eq!(q.pop_next(), Some(ElevatedCommand::MoveDelta { dx: 20, dy: 0 }));
        assert_eq!(q.pop_next(), None);

        // Direction-reversing moves respect MAX_CLIENT_QUEUE_LEN and trigger shutdown on overflow.
        let mut overflowed = false;
        for i in 0..(MAX_CLIENT_QUEUE_LEN + 10) {
            let dx = if i % 2 == 0 { 5 } else { -5 };
            if q.enqueue(&ElevatedCommand::MoveDelta { dx, dy: 0 }).is_err() {
                overflowed = true;
                break;
            }
        }
        assert!(overflowed, "direction-reversing moves must enforce MAX_CLIENT_QUEUE_LEN");
        assert!(q.shutdown);
        assert_eq!(q.pop_next(), None, "shutdown must immediately drop queued items");

        // Shutdown always takes priority over already-queued commands.
        let mut q2 = ClientQueueState::new();
        q2.enqueue(&ElevatedCommand::Key {
            vk: 0x41,
            extended: false,
            key_up: false,
        })
        .unwrap();
        q2.request_shutdown();
        assert_eq!(q2.pop_next(), None);
    }

    #[test]
    fn release_held_with_retries_retains_failed_items_and_reports_failures() {
        let mut held_keys = vec![(0x11, false), (0x12, false)];
        let mut held_buttons = vec![0u8];
        let mut key_attempts = 0usize;
        let mut btn_attempts = 0usize;

        let failures = release_held_with_retries(
            &mut held_keys,
            &mut held_buttons,
            3,
            |vk, _ext| {
                key_attempts += 1;
                // 0x11 succeeds on 2nd pass; 0x12 fails all 3 passes.
                u64::from(!(vk == 0x11 && key_attempts >= 3))
            },
            |_btn| {
                btn_attempts += 1;
                // Button succeeds on 2nd pass.
                u64::from(btn_attempts < 2)
            },
            || {},
        );

        assert_eq!(held_keys, vec![(0x12, false)], "permanently failed key must stay tracked");
        assert!(held_buttons.is_empty(), "button released on retry must be cleared");
        assert_eq!(failures, 1 + 3 + 1, "all failed attempts across passes must be counted");
    }

    #[test]
    fn pixel_to_win_abs_norm_roundtrips_every_pixel_without_off_by_one() {
        for dim in [1080u32, 1440, 1920, 2160, 3440, 3840, 5360] {
            for px in 0..dim {
                let norm = pixel_to_win_abs_norm(f64::from(px), dim);
                assert!((0..=65535).contains(&norm));
                // Win32 `SendInput(MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)` bucket formula.
                let win_floor_px = ((u64::from(norm as u32) * u64::from(dim)) >> 16) as u32;
                assert_eq!(
                    win_floor_px, px,
                    "floor mapping mismatch for dim={dim} px={px} norm={norm}"
                );
                // Also verify round-to-nearest against [0..dim-1].
                let win_round_px =
                    ((f64::from(norm) * f64::from(dim - 1)) / 65535.0).round() as u32;
                assert_eq!(
                    win_round_px, px,
                    "round mapping mismatch for dim={dim} px={px} norm={norm}"
                );
            }
        }
    }

    #[test]
    fn win_absolute_cursor_accumulates_deltas_with_zero_drift_and_resyncs_on_invalidate() {
        let mut cursor = WinAbsoluteCursor::new(3440, 1440);
        // Enter from Mac at right edge of 3440x1440 ultrawide.
        let entry_norm = cursor.warp(3429.0, 686.44).expect("valid warp");
        assert_eq!(entry_norm.0, pixel_to_win_abs_norm(3429.0, 3440));
        assert_eq!(entry_norm.1, pixel_to_win_abs_norm(686.44, 1440));

        // 200 small slow downward steps (+0.4px) followed by 8 larger fast upward steps (-10.0px):
        // total vertical delta = +80.0 - 80.0 = 0.0 -> zero drift regardless of speed/step size!
        for _ in 0..200 {
            let _ = cursor.move_delta(-2.5, 0.4, || (0.0, 0.0));
        }
        for _ in 0..8 {
            let _ = cursor.move_delta(62.5, -10.0, || (0.0, 0.0));
        }
        let (x, y) = cursor.position();
        assert!((x - 3429.0).abs() < 1e-4, "expected x=3429.0, got {x}");
        assert!((y - 686.44).abs() < 1e-4, "expected y=686.44, got {y}");

        // After invalidate (FocusLeave), a standalone move_delta resyncs from OS cursor position.
        cursor.invalidate();
        let resynced = cursor
            .move_delta(10.0, -5.0, || (500.0, 300.0))
            .expect("valid resynced delta");
        assert_eq!(cursor.position(), (510.0, 295.0));
        assert_eq!(resynced, (pixel_to_win_abs_norm(510.0, 3440), pixel_to_win_abs_norm(295.0, 1440)));

        // Non-finite inputs must be ignored without corrupting cursor state.
        assert_eq!(cursor.move_delta(f32::NAN, 1.0, || (0.0, 0.0)), None);
        assert_eq!(cursor.warp(f32::INFINITY, 10.0), None);
        assert_eq!(cursor.position(), (510.0, 295.0));
    }

    #[test]
    fn client_queue_coalesces_consecutive_warps_but_preserves_click_ordering() {
        let mut q = ClientQueueState::new();
        q.enqueue(&ElevatedCommand::WarpAbsolute {
            norm_x: 1000,
            norm_y: 2000,
        })
        .unwrap();
        q.enqueue(&ElevatedCommand::WarpAbsolute {
            norm_x: 1500,
            norm_y: 2500,
        })
        .unwrap();
        q.enqueue(&ElevatedCommand::MouseButton {
            button_code: 0,
            button_up: false,
        })
        .unwrap();
        q.enqueue(&ElevatedCommand::WarpAbsolute {
            norm_x: 3000,
            norm_y: 4000,
        })
        .unwrap();
        q.enqueue(&ElevatedCommand::WarpAbsolute {
            norm_x: 3500,
            norm_y: 4500,
        })
        .unwrap();

        assert_eq!(
            q.pop_next(),
            Some(ElevatedCommand::WarpAbsolute {
                norm_x: 1500,
                norm_y: 2500,
            })
        );
        assert_eq!(
            q.pop_next(),
            Some(ElevatedCommand::MouseButton {
                button_code: 0,
                button_up: false,
            })
        );
        assert_eq!(
            q.pop_next(),
            Some(ElevatedCommand::WarpAbsolute {
                norm_x: 3500,
                norm_y: 4500,
            })
        );
        assert_eq!(q.pop_next(), None);
    }
}
