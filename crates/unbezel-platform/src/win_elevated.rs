//! Windows elevated input architecture:
//! - **Primary (`LocalSystem` Windows Service — `UnbezelInputService`)**:
//!   - Installed once with the `perMachine` Windows installer (`--ensure-windows-service`) or on
//!     demand from Settings, running `unbezel-app.exe --windows-service` as `LocalSystem` in
//!     Session 0.
//!   - Monitors the active interactive console session (`WTSGetActiveConsoleSessionId`) and spawns
//!     a `LocalSystem` Session-N worker (`--elevated-input-agent`) inside that session so `SendInput`,
//!     `OpenInputDesktop` / `SetThreadDesktop` (`Default` + `Winlogon` UAC / Lock Screen Secure
//!     Desktop), and `sas.dll!SendSAS` work out-of-the-box for Administrator windows, consoles,
//!     Task Manager, and UAC prompts.
//!   - The desktop GUI (`unbezel-app.exe`) stays at Medium Integrity Level (preserving Windows
//!     Explorer OLE drag-and-drop onto the Shared Coffee Table and viewer windows).
//!   - When running from an Admin-protected install path (`Program Files`), the service points
//!     directly at the installed binary (zero duplicate copy, zero version drift). When enabled from
//!     a user-writable directory, the binary is copied into Admin+SYSTEM-only
//!     `<SystemDrive>\ProgramData\Unbezel\elevated\unbezel-helper.exe` with protected DACL
//!     `O:BAG:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)` so `LocalSystem` never executes a user-writable
//!     file.
//! - **Legacy fallback (per-SID `RunLevel=HighestAvailable` Scheduled Task, `--elevated-input-helper`)**:
//!   - Preserved seamlessly for existing installations that have a registered scheduled task but no
//!     system service.
//! - All pipe I/O uses `FILE_FLAG_OVERLAPPED` with strict deadlines (`CancelIoEx`), a dedicated
//!   non-blocking client worker thread, and disconnect/watchdog cleanup that always releases held
//!   synthetic keys and mouse buttons.

#![allow(unsafe_code, clippy::cast_possible_wrap)]

use serde::{Deserialize, Serialize};

/// Prefix for per-SID Task Scheduler task names registered once via UAC (legacy fallback).
pub const ELEVATED_TASK_PREFIX: &str = "UnbezelElevatedInputHelper";
/// Canonical Windows SCM service name for the `LocalSystem` elevated input supervisor.
pub const ELEVATED_SERVICE_NAME: &str = "UnbezelInputService";
/// Human-readable display name shown in `services.msc`.
pub const ELEVATED_SERVICE_DISPLAY_NAME: &str = "Unbezel Elevated Input Service";

/// Magic header for the binary Named Pipe handshake (`UBEL`).
pub const HANDSHAKE_MAGIC: [u8; 4] = *b"UBEL";
/// Legacy per-SID scheduled-task handshake version (includes 32-byte single-use nonce).
pub const HANDSHAKE_VERSION: u8 = 3;
/// `LocalSystem` session-agent service pipe handshake version (same-session + canonical exe check).
pub const SERVICE_HANDSHAKE_VERSION: u8 = 4;
/// Magic header for the `LocalSystem` Secure Desktop capture Named Pipe handshake (`UBEC`).
pub const CAPTURE_HANDSHAKE_MAGIC: [u8; 4] = *b"UBEC";
/// `LocalSystem` session-agent capture pipe protocol version.
pub const SERVICE_CAPTURE_HANDSHAKE_VERSION: u8 = 1;
/// Magic header for the `LocalSystem` Ed25519-verified silent update Named Pipe handshake (`UBEU`).
pub const UPDATE_HANDSHAKE_MAGIC: [u8; 4] = *b"UBEU";
/// `LocalSystem` session-agent signed-update pipe protocol version.
pub const SERVICE_UPDATE_HANDSHAKE_VERSION: u8 = 1;
/// Maximum serialized byte size of an [`ElevatedUpdateRequest`] frame.
pub const MAX_ELEVATED_UPDATE_REQ_BYTES: usize = 8192;
/// Maximum serialized byte size of a silent-update response message.
pub const MAX_ELEVATED_UPDATE_RESP_BYTES: usize = 2048;
/// Maximum update archive size copied by `LocalSystem` into protected staging (512 MiB).
pub const MAX_ELEVATED_UPDATE_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum display dimension accepted on the elevated Secure Desktop capture pipe.
pub const MAX_ELEVATED_CAPTURE_DIM: u32 = 8192;
/// Maximum BGRA frame payload accepted on the elevated Secure Desktop capture pipe (64 MiB).
pub const MAX_ELEVATED_CAPTURE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum UTF-8 error message length transmitted over the elevated capture pipe.
pub const MAX_ELEVATED_CAPTURE_ERR_BYTES: usize = 1024;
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
    /// True when the `LocalSystem` Windows service (`UnbezelInputService`) is registered in SCM.
    pub service_installed: bool,
    /// True when `UnbezelInputService` is currently `SERVICE_RUNNING`.
    pub service_running: bool,
    /// True when the current user's legacy per-SID elevated helper scheduled task is registered.
    pub task_installed: bool,
    /// True when the Named Pipe connection to either the `LocalSystem` service agent or legacy
    /// High-IL helper is currently active.
    pub helper_connected: bool,
    /// True when the Admin-protected helper/service binary copy is older/incompatible with the
    /// current app version and requires a one-click elevated repair/upgrade.
    pub helper_outdated: bool,
    /// Cumulative count of local Medium-IL `SendInput` calls returning `0` (possible UIPI block).
    pub uipi_blocked_count: u64,
    /// Cumulative count of elevated helper/service `SendInput` calls that returned fewer events
    /// than requested (e.g. Secure Desktop / UAC prompt).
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
    /// Executes an atomic zero-net-displacement absolute cursor wake nudge on the active desktop.
    WakeNudge,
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

/// Builds the deterministic per-user Named Pipe name scoped to the user's SID hash (legacy task).
pub fn pipe_name_for_sid(user_sid: &str) -> String {
    let hash = fnv1a_64(user_sid.as_bytes());
    format!(r"\\.\pipe\unbezel-elevated-input-{hash:016x}")
}

/// Builds the session-scoped Named Pipe name served by the `LocalSystem` Session-N input agent.
pub fn service_pipe_name_for_session(session_id: u32) -> String {
    format!(r"\\.\pipe\unbezel-input-service-s{session_id}")
}

/// Builds the session-scoped Named Pipe name served by the `LocalSystem` Session-N Secure Desktop
/// (`WinSta0\Winlogon` / UAC) screen capture server.
pub fn service_capture_pipe_name_for_session(session_id: u32) -> String {
    format!(r"\\.\pipe\unbezel-capture-service-s{session_id}")
}

/// Builds the session-scoped Named Pipe name served by the `LocalSystem` Session-N signed
/// zero-UAC self-update receiver.
pub fn service_update_pipe_name_for_session(session_id: u32) -> String {
    format!(r"\\.\pipe\unbezel-update-service-s{session_id}")
}

/// Builds the global named manual-reset stop event signaled by Session-0 `UnbezelInputService`
/// to gracefully terminate its Session-N input agent before releasing held keys.
pub fn service_agent_stop_event_name(session_id: u32) -> String {
    format!(r"Global\UnbezelInputAgentStop-s{session_id}")
}

/// SDDL for the `LocalSystem` Session-N service pipe: owned by `SYSTEM` (`O:SY`), full access for
/// `SYSTEM`/`Administrators`, and read/write for interactive authenticated desktop clients at
/// Medium IL or higher (blocking Low-IL / `AppContainer` sandboxes; clients are further pinned by
/// Session ID + canonical path).
pub const fn service_pipe_sddl() -> &'static str {
    "O:SYD:(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGW;;;AU)S:(ML;;NW;;;ME)"
}

/// SDDL for the `LocalSystem` Session-N input agent process object: full access for `SYSTEM` and
/// `Administrators`, plus strictly read-only `PROCESS_QUERY_LIMITED_INFORMATION` (`0x1000`) for
/// `Authenticated Users` so the non-elevated GUI client can verify the agent's canonical binary path.
pub const fn service_agent_process_sddl() -> &'static str {
    "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x1000;;;AU)"
}

/// SDDL for the Session-0 → Session-N stop event (`SYSTEM` & `Administrators` only).
pub const fn service_stop_event_sddl() -> &'static str {
    "D:(A;;GA;;;SY)(A;;GA;;;BA)"
}

/// Returns `true` when `raw_path` resides inside a standard Windows Administrator-protected
/// directory (`<drive>\Program Files\`, `<drive>\Program Files (x86)\`, or
/// `<drive>\ProgramData\Unbezel\elevated\`), so `LocalSystem` can safely execute it in place
/// without copying or risking non-admin binary replacement.
pub fn is_admin_protected_install_path(raw_path: &str, system_drive: &str) -> bool {
    let norm = raw_path
        .trim()
        .strip_prefix(r"\\?\")
        .unwrap_or(raw_path.trim())
        .replace('/', "\\")
        .to_ascii_lowercase();
    if norm.contains(r"\..\") || norm.ends_with(r"\..") {
        return false;
    }
    let drive = system_drive.trim().trim_end_matches('\\').to_ascii_lowercase();
    if drive.len() != 2 || !drive.as_bytes()[0].is_ascii_alphabetic() || drive.as_bytes()[1] != b':'
    {
        return false;
    }
    let prefixes = [
        format!(r"{drive}\program files\"),
        format!(r"{drive}\program files (x86)\"),
        format!(r"{drive}\programdata\unbezel\elevated\"),
    ];
    prefixes.iter().any(|p| norm.starts_with(p))
}

/// Progressive Win32 `OpenInputDesktop` access masks matching proven Windows service hosts:
/// try full access first, then fall back to minimal bind/input masks when `Winlogon` ACLs
/// restrict `GENERIC_ALL`.
#[cfg(any(target_os = "windows", test))]
pub(crate) const fn win_input_desktop_access_masks(write_access: bool) -> &'static [u32] {
    if write_access {
        // GENERIC_ALL (0x1000_0000), ALL_ACCESS (0x01FF),
        // DESKTOP_READOBJECTS|WRITEOBJECTS|HOOKCONTROL (0x0089),
        // DESKTOP_READOBJECTS|WRITEOBJECTS (0x0081).
        &[0x1000_0000, 0x01FF, 0x0089, 0x0081]
    } else {
        // Querying desktop name only needs DESKTOP_READOBJECTS (0x0001) before wider fallbacks.
        &[0x0001, 0x01FF, 0x1000_0000]
    }
}

/// Win32 `KEYEVENTF_EXTENDEDKEY` / `KEYEVENTF_KEYUP` flag constants mirrored for pure unit testing.
#[cfg(any(target_os = "windows", test))]
pub(crate) const WIN_KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
#[cfg(any(target_os = "windows", test))]
pub(crate) const WIN_KEYEVENTF_KEYUP: u32 = 0x0002;

/// Combines a `MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX)` result with `extended` and `key_up` into
/// `(wScan, dwFlags)` for Win32 `KEYBDINPUT`.
///
/// Populating the hardware scan code (`wScan`) ensures Windows 10/11 `LogonUI.exe` password/PIN
/// inputs and Secure Desktop controls accept synthetic `SendInput` keystrokes instead of dropping
/// `wScan == 0` events.
#[cfg(any(target_os = "windows", test))]
pub(crate) const fn build_win_keybd_scan_and_flags(
    mapped_vsc_ex: u32,
    extended: bool,
    key_up: bool,
) -> (u16, u32) {
    let scan = (mapped_vsc_ex & 0x00FF) as u16;
    let is_extended = extended || (mapped_vsc_ex & 0xFF00) == 0xE000;
    let mut flags = if is_extended {
        WIN_KEYEVENTF_EXTENDEDKEY
    } else {
        0
    };
    if key_up {
        flags |= WIN_KEYEVENTF_KEYUP;
    }
    (scan, flags)
}

/// Returns how frequently `DesktopInputDispatcher` re-checks the active Windows input desktop
/// (`Default` vs `Winlogon`) before dispatching `cmd`.
///
/// Discrete keyboard/click/SAS commands use a tight `20 ms` interval so typing immediately after
/// dismissing the Windows Lock Screen curtain never lands on the stale `Default` desktop, while
/// high-frequency mouse movement keeps the lightweight `150 ms` cadence.
#[cfg(any(target_os = "windows", test))]
pub(crate) const fn input_desktop_refresh_interval(cmd: &ElevatedCommand) -> std::time::Duration {
    match cmd {
        ElevatedCommand::Key { .. }
        | ElevatedCommand::MouseButton { .. }
        | ElevatedCommand::TypeUnicode { .. }
        | ElevatedCommand::ReleaseAll
        | ElevatedCommand::SendSas
        | ElevatedCommand::WakeNudge => std::time::Duration::from_millis(20),
        ElevatedCommand::MoveDelta { .. }
        | ElevatedCommand::WarpAbsolute { .. }
        | ElevatedCommand::Scroll { .. }
        | ElevatedCommand::Ping
        | ElevatedCommand::Shutdown => std::time::Duration::from_millis(150),
    }
}

/// Returns `true` when the active input worker thread should respawn to bind `active_desktop`.
///
/// Unlike an earlier guard that skipped empty `bound_desktop`, this recovers automatically even if
/// initial desktop binding failed transiently during session startup or desktop transition.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn needs_input_desktop_rebind(bound_desktop: &str, active_desktop: &str) -> bool {
    !active_desktop.is_empty()
        && (bound_desktop.is_empty() || !bound_desktop.eq_ignore_ascii_case(active_desktop))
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
        ElevatedCommand::WakeNudge => out.push(11),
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
        11 => Ok(ElevatedCommand::WakeNudge),
        other => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unknown elevated command tag {other}"),
        )),
    }
}

/// Whitelisted screen-capture requests accepted by the `LocalSystem` Session-N capture pipe.
///
/// Strictly read-only frame queries — zero command execution, file access, or input mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevatedCaptureRequest {
    CaptureDisplay { display_index: u32, max_width: u32 },
    Shutdown,
}

/// Raw tightly-packed opaque BGRA8 frame returned by the `LocalSystem` Secure Desktop capture pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElevatedCapturedFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Monitor rectangle used for canonical display-index selection on the `LocalSystem` capture thread.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CaptureMonitorRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// Selects the target monitor matching `display_index` in canonical order (primary `(0, 0)` first,
/// then ascending `(left, top)`), falling back to the primary monitor when out of bounds.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn select_canonical_capture_monitor(
    monitors: &[CaptureMonitorRect],
    display_index: u32,
) -> Option<CaptureMonitorRect> {
    let mut valid: Vec<CaptureMonitorRect> = monitors
        .iter()
        .copied()
        .filter(|m| m.width > 0 && m.height > 0)
        .collect();
    if valid.is_empty() {
        return None;
    }
    valid.sort_by_key(|m| (!(m.left == 0 && m.top == 0), m.left, m.top));
    valid
        .get(display_index as usize)
        .or_else(|| valid.first())
        .copied()
}

/// Computes bounded output dimensions `(dst_w, dst_h)` for `LocalSystem` GDI display capture.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn compute_capture_scaled_dims(src_w: u32, src_h: u32, max_width: u32) -> (u32, u32) {
    let sw = src_w.clamp(1, MAX_ELEVATED_CAPTURE_DIM);
    let sh = src_h.clamp(1, MAX_ELEVATED_CAPTURE_DIM);
    if max_width > 0 && sw > max_width {
        let dst_w = max_width.clamp(1, MAX_ELEVATED_CAPTURE_DIM);
        let dst_h = ((u64::from(sh) * u64::from(dst_w)) / u64::from(sw))
            .clamp(1, u64::from(MAX_ELEVATED_CAPTURE_DIM)) as u32;
        (dst_w, dst_h)
    } else {
        (sw, sh)
    }
}

/// Encodes an [`ElevatedCaptureRequest`] into a compact binary frame for the local capture pipe.
pub fn encode_capture_request(req: ElevatedCaptureRequest, out: &mut Vec<u8>) {
    out.clear();
    match req {
        ElevatedCaptureRequest::CaptureDisplay {
            display_index,
            max_width,
        } => {
            out.push(1);
            out.extend_from_slice(&display_index.to_le_bytes());
            out.extend_from_slice(&max_width.to_le_bytes());
        }
        ElevatedCaptureRequest::Shutdown => {
            out.push(2);
        }
    }
}

/// Reads and decodes a single [`ElevatedCaptureRequest`] from a byte reader.
pub fn read_capture_request<R: std::io::Read>(
    reader: &mut R,
) -> std::io::Result<ElevatedCaptureRequest> {
    let mut tag = [0u8; 1];
    reader.read_exact(&mut tag)?;
    match tag[0] {
        1 => {
            let mut buf = [0u8; 8];
            reader.read_exact(&mut buf)?;
            Ok(ElevatedCaptureRequest::CaptureDisplay {
                display_index: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
                max_width: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            })
        }
        2 => Ok(ElevatedCaptureRequest::Shutdown),
        other => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unknown elevated capture request tag {other}"),
        )),
    }
}

/// Encodes a Secure Desktop capture response (either BGRA8 frame or bounded UTF-8 error message).
pub fn encode_capture_response(
    res: &Result<ElevatedCapturedFrame, String>,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    out.clear();
    match res {
        Ok(frame) => {
            if frame.width == 0
                || frame.height == 0
                || frame.width > MAX_ELEVATED_CAPTURE_DIM
                || frame.height > MAX_ELEVATED_CAPTURE_DIM
            {
                return Err(format!(
                    "elevated capture dimensions out of bounds: {}x{}",
                    frame.width, frame.height
                ));
            }
            let expected = (frame.width as usize)
                .saturating_mul(frame.height as usize)
                .saturating_mul(4);
            if frame.bgra.len() != expected || expected > MAX_ELEVATED_CAPTURE_BYTES {
                return Err(format!(
                    "elevated capture payload size mismatch: len={} expected={expected}",
                    frame.bgra.len()
                ));
            }
            out.reserve(13 + expected);
            out.push(0);
            out.extend_from_slice(&frame.width.to_le_bytes());
            out.extend_from_slice(&frame.height.to_le_bytes());
            out.extend_from_slice(&(expected as u32).to_le_bytes());
            out.extend_from_slice(&frame.bgra);
        }
        Err(msg) => {
            let bytes = msg.as_bytes();
            let clamped_len = bytes.len().min(MAX_ELEVATED_CAPTURE_ERR_BYTES);
            // Truncate cleanly on a UTF-8 char boundary if error text was unexpectedly long.
            let mut valid_len = clamped_len;
            while valid_len > 0 && std::str::from_utf8(&bytes[..valid_len]).is_err() {
                valid_len -= 1;
            }
            out.reserve(3 + valid_len);
            out.push(1);
            out.extend_from_slice(&(valid_len as u16).to_le_bytes());
            out.extend_from_slice(&bytes[..valid_len]);
        }
    }
    Ok(())
}

/// Reads and validates a single Secure Desktop capture response from a byte reader.
pub fn read_capture_response<R: std::io::Read>(
    reader: &mut R,
) -> std::io::Result<Result<ElevatedCapturedFrame, String>> {
    let mut status = [0u8; 1];
    reader.read_exact(&mut status)?;
    match status[0] {
        0 => {
            let mut hdr = [0u8; 12];
            reader.read_exact(&mut hdr)?;
            let width = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let height = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
            let byte_len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
            if width == 0
                || height == 0
                || width > MAX_ELEVATED_CAPTURE_DIM
                || height > MAX_ELEVATED_CAPTURE_DIM
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "elevated capture dimensions out of bounds",
                ));
            }
            let expected = (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4);
            if byte_len != expected || byte_len > MAX_ELEVATED_CAPTURE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "elevated capture byte length out of bounds",
                ));
            }
            let mut bgra = vec![0u8; byte_len];
            reader.read_exact(&mut bgra)?;
            Ok(Ok(ElevatedCapturedFrame {
                width,
                height,
                bgra,
            }))
        }
        1 => {
            let mut len_buf = [0u8; 2];
            reader.read_exact(&mut len_buf)?;
            let msg_len = usize::from(u16::from_le_bytes(len_buf));
            if msg_len > MAX_ELEVATED_CAPTURE_ERR_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "elevated capture error length exceeds cap",
                ));
            }
            let mut raw = vec![0u8; msg_len];
            reader.read_exact(&mut raw)?;
            Ok(Err(String::from_utf8_lossy(&raw).into_owned()))
        }
        other => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unknown elevated capture response tag {other}"),
        )),
    }
}

/// Signed silent-update request sent by the Medium-IL GUI to the `LocalSystem` Session-N agent.
///
/// The agent never executes or trusts `archive_path` in place: it copies the archive into an
/// Admin+SYSTEM-only staging directory (`PROTECTED_HELPER_DIR_SDDL`) first, resolves the trusted
/// target executable from Admin-only install metadata (never from client input), and spawns a
/// protected `LocalSystem` applier that strictly verifies the compile-time Ed25519 signature and
/// semver monotonicity (`new_ver > current_ver`) before replacing any file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElevatedUpdateRequest {
    pub archive_path: String,
    pub archive_ext: String,
    pub version: String,
    pub platform_key: String,
    pub signature_b64: String,
}

/// Admin+SYSTEM-only job descriptor written into `<ProgramData>\Unbezel\elevated\update-staging\`
/// by the Session-N `LocalSystem` agent and re-validated by `--apply-signed-service-update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedUpdateJob {
    pub payload_path: String,
    pub archive_ext: String,
    pub target_exe_path: String,
    pub version: String,
    pub platform_key: String,
    pub signature_b64: String,
    pub client_pid: u32,
    pub session_id: u32,
}

/// Validates syntax and security bounds on an [`ElevatedUpdateRequest`] before any filesystem I/O.
pub fn validate_elevated_update_request(req: &ElevatedUpdateRequest) -> Result<(), String> {
    if req.archive_path.trim().is_empty()
        || req.archive_path.len() > 2048
        || req.archive_path.contains('\0')
    {
        return Err("更新包路径非法或过长".to_owned());
    }
    if req.archive_ext != "zip" {
        return Err(format!("系统服务静默更新仅支持 .zip 压缩包: {}", req.archive_ext));
    }
    let ver = req.version.trim();
    if ver.is_empty()
        || ver.len() > 64
        || !ver
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        return Err(format!("更新版本号格式非法: {}", req.version));
    }
    if !matches!(
        req.platform_key.as_str(),
        "windows-x86_64" | "windows-aarch64"
    ) {
        return Err(format!("不支持的 Windows 平台标识: {}", req.platform_key));
    }
    let sig = req.signature_b64.trim();
    if sig.is_empty()
        || sig.len() > 256
        || !sig
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return Err("缺少有效的 Ed25519 更新签名".to_owned());
    }
    Ok(())
}

/// Encodes an [`ElevatedUpdateRequest`] into a length-prefixed JSON frame for the update pipe.
pub fn encode_update_request(
    req: &ElevatedUpdateRequest,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    validate_elevated_update_request(req)?;
    let json = serde_json::to_vec(req).map_err(|e| format!("serialize update request failed: {e}"))?;
    if json.len() > MAX_ELEVATED_UPDATE_REQ_BYTES {
        return Err(format!(
            "update request frame ({} bytes) exceeds cap ({MAX_ELEVATED_UPDATE_REQ_BYTES})",
            json.len()
        ));
    }
    out.clear();
    out.reserve(4 + json.len());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&json);
    Ok(())
}

/// Reads and validates a single [`ElevatedUpdateRequest`] frame from a byte reader.
pub fn read_update_request<R: std::io::Read>(
    reader: &mut R,
) -> std::io::Result<ElevatedUpdateRequest> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_ELEVATED_UPDATE_REQ_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "elevated update request frame length out of bounds",
        ));
    }
    let mut raw = vec![0u8; len];
    reader.read_exact(&mut raw)?;
    let req: ElevatedUpdateRequest = serde_json::from_slice(&raw).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid elevated update request JSON: {e}"),
        )
    })?;
    validate_elevated_update_request(&req)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(req)
}

/// Encodes a silent-update response (`Ok(())` or bounded UTF-8 error message).
pub fn encode_update_response(res: &Result<(), String>, out: &mut Vec<u8>) {
    out.clear();
    match res {
        Ok(()) => out.push(0),
        Err(msg) => {
            let bytes = msg.as_bytes();
            let mut valid_len = bytes.len().min(MAX_ELEVATED_UPDATE_RESP_BYTES);
            while valid_len > 0 && std::str::from_utf8(&bytes[..valid_len]).is_err() {
                valid_len -= 1;
            }
            out.reserve(3 + valid_len);
            out.push(1);
            out.extend_from_slice(&(valid_len as u16).to_le_bytes());
            out.extend_from_slice(&bytes[..valid_len]);
        }
    }
}

/// Reads a silent-update response from a byte reader.
pub fn read_update_response<R: std::io::Read>(
    reader: &mut R,
) -> std::io::Result<Result<(), String>> {
    let mut status = [0u8; 1];
    reader.read_exact(&mut status)?;
    match status[0] {
        0 => Ok(Ok(())),
        1 => {
            let mut len_buf = [0u8; 2];
            reader.read_exact(&mut len_buf)?;
            let len = usize::from(u16::from_le_bytes(len_buf));
            if len > MAX_ELEVATED_UPDATE_RESP_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "elevated update response length exceeds cap",
                ));
            }
            let mut raw = vec![0u8; len];
            reader.read_exact(&mut raw)?;
            Ok(Err(String::from_utf8_lossy(&raw).into_owned()))
        }
        other => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unknown elevated update response tag {other}"),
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
            atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering},
            mpsc,
        },
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use serde::{Deserialize, Serialize};
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_CANCELLED, ERROR_INVALID_PARAMETER, ERROR_IO_PENDING,
            ERROR_PIPE_CONNECTED, FreeLibrary, GENERIC_READ, GENERIC_WRITE, HANDLE,
            INVALID_HANDLE_VALUE, LPARAM, LUID, LocalFree, NO_ERROR, RECT, WAIT_OBJECT_0,
            WAIT_TIMEOUT,
        },
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap,
            CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors,
            GetDC, GetDIBits, HALFTONE, HDC, HMONITOR, ReleaseDC, SRCCOPY, SelectObject,
            SetBrushOrgEx, SetStretchBltMode, StretchBlt,
        },
        Security::{
            ACL, AdjustTokenPrivileges, Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
                SetSecurityInfo,
            },
            Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
            DACL_SECURITY_INFORMATION, DuplicateTokenEx, GROUP_SECURITY_INFORMATION,
            GetSecurityDescriptorDacl, GetSecurityDescriptorGroup, GetSecurityDescriptorOwner,
            GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID, SE_PRIVILEGE_ENABLED, SECURITY_ATTRIBUTES, SecurityImpersonation,
            SetTokenInformation, TOKEN_ADJUST_PRIVILEGES, TOKEN_ALL_ACCESS, TOKEN_DUPLICATE,
            TOKEN_ELEVATION, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER, TokenElevation,
            TokenPrimary, TokenSessionId, TokenUIAccess, TokenUser,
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
            RemoteDesktop::{
                ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTS_PROCESS_INFOW,
                WTSEnumerateProcessesW, WTSFreeMemory, WTSGetActiveConsoleSessionId,
                WTSQueryUserToken,
            },
            Services::{
                CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW,
                QueryServiceStatus, RegisterServiceCtrlHandlerExW, SC_MANAGER_CONNECT,
                SERVICE_ACCEPT_POWEREVENT, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN,
                SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_POWEREVENT,
                SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
                SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING,
                SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP, SERVICE_STOP_PENDING,
                SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
                StartServiceCtrlDispatcherW, StartServiceW,
            },
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                CreateEventW, CreateProcessAsUserW, GetCurrentProcess, GetCurrentProcessId,
                GetCurrentThreadId, GetExitCodeProcess, OpenEventW, OpenProcess, OpenProcessToken,
                PROCESS_INFORMATION, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, ResetEvent, STARTUPINFOW,
                SetEvent, TerminateProcess, WaitForMultipleObjects, WaitForSingleObject,
            },
        },
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
                SetThreadDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
                KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MAPVK_VK_TO_VSC_EX, MOUSEEVENTF_ABSOLUTE,
                MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
                MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
                MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MapVirtualKeyW,
                SendInput,
            },
            Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::{
                GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
                SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, XBUTTON1, XBUTTON2,
            },
        },
    };

    use super::{
        CAPTURE_HANDSHAKE_MAGIC, CaptureMonitorRect, ClientQueueState,
        ELEVATED_SERVICE_DISPLAY_NAME, ELEVATED_SERVICE_NAME, ElevatedCaptureRequest,
        ElevatedCapturedFrame, ElevatedCommand, ElevatedUpdateRequest, HANDSHAKE_ACK_OK,
        HANDSHAKE_MAGIC, HANDSHAKE_NONCE_LEN, HANDSHAKE_VERSION, MAX_ELEVATED_UPDATE_ARCHIVE_BYTES,
        PING_ACK_BYTE, PROTECTED_HELPER_DIR_SDDL, ProtectedUpdateJob,
        SERVICE_CAPTURE_HANDSHAKE_VERSION, SERVICE_HANDSHAKE_VERSION,
        SERVICE_UPDATE_HANDSHAKE_VERSION, UPDATE_HANDSHAKE_MAGIC, build_scheduled_task_xml,
        build_win_keybd_scan_and_flags, compute_capture_scaled_dims, encode_base64,
        encode_capture_request, encode_capture_response, encode_command,
        encode_powershell_utf16le_base64, encode_update_request, encode_update_response,
        input_desktop_refresh_interval, is_admin_protected_install_path, is_valid_windows_sid,
        needs_input_desktop_rebind, pipe_name_for_sid, pipe_sddl_for_sid, read_capture_request,
        read_capture_response, read_command, read_update_request, read_update_response,
        release_held_with_retries, select_canonical_capture_monitor, service_agent_process_sddl,
        service_agent_stop_event_name, service_capture_pipe_name_for_session,
        service_pipe_name_for_session, service_pipe_sddl, service_stop_event_sddl,
        service_update_pipe_name_for_session, task_name_for_sid, task_sddl_for_sid,
        validate_elevated_update_request, win_input_desktop_access_masks,
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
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

    fn sc_exe_path() -> PathBuf {
        system32_dir().join("sc.exe")
    }

    fn reg_exe_path() -> PathBuf {
        system32_dir().join("reg.exe")
    }

    fn powershell_exe_path() -> PathBuf {
        system32_dir()
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe")
    }

    fn system_drive_prefix() -> String {
        let sys = system32_dir();
        let s = sys.to_string_lossy();
        if s.len() >= 2 && s.as_bytes()[1] == b':' {
            s[..2].to_owned()
        } else {
            "C:".to_owned()
        }
    }

    /// Resolves `<SystemDrive>\ProgramData` strictly from kernel `GetSystemDirectoryW` without
    /// trusting process environment variables.
    fn program_data_dir() -> PathBuf {
        PathBuf::from(format!("{}\\", system_drive_prefix())).join("ProgramData")
    }

    fn windows_dir() -> PathBuf {
        let sys = system32_dir();
        sys.parent().map_or_else(
            || PathBuf::from(format!("{}\\Windows", system_drive_prefix())),
            Path::to_path_buf,
        )
    }

    fn current_process_session_id() -> Option<u32> {
        let mut sid = 0u32;
        // SAFETY: Queries Terminal Services session ID for the current process.
        let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &raw mut sid) };
        (ok != 0).then_some(sid)
    }

    fn process_session_id(pid: u32) -> Option<u32> {
        let mut sid = 0u32;
        // SAFETY: Read-only Win32 query for `pid`'s session ID.
        let ok = unsafe { ProcessIdToSessionId(pid, &raw mut sid) };
        (ok != 0).then_some(sid)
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

    fn service_diag_log_path() -> PathBuf {
        protected_helper_dir().join("service-diag.log")
    }

    fn append_service_diag_log(tag: &str, msg: &str) {
        let dir = protected_helper_dir();
        if !dir.is_dir() {
            let _ = ensure_secure_admin_dir(&program_data_dir().join("Unbezel"));
            let _ = ensure_secure_admin_dir(&dir);
        }
        let path = service_diag_log_path();
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.len() > 128 * 1024
        {
            let prev = dir.join("service-diag.log.prev");
            let src_w = to_wide_nul(&path.to_string_lossy());
            let dst_w = to_wide_nul(&prev.to_string_lossy());
            // SAFETY: Best-effort Win32 atomic log rotation with replace-existing.
            unsafe {
                let _ = MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), MOVEFILE_REPLACE_EXISTING);
            }
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            let ts = now_epoch_ms();
            let pid = std::process::id();
            let compact = msg.trim().replace(['\r', '\n'], " ");
            let _ = writeln!(f, "[{ts}] [pid={pid}] [{tag}] {compact}");
        }
    }

    fn enable_token_privilege_on(token: HANDLE, name: &str) -> bool {
        let wide = to_wide_nul(name);
        // SAFETY: Standard Win32 privilege enable on a valid open process/primary token handle.
        unsafe {
            let mut luid = LUID {
                LowPart: 0,
                HighPart: 0,
            };
            if LookupPrivilegeValueW(ptr::null(), wide.as_ptr(), &raw mut luid) == 0 {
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
            ok != 0 && err == Some(0)
        }
    }

    fn enable_service_privileges_on(token: HANDLE) {
        for priv_name in [
            "SeDebugPrivilege",
            "SeTcbPrivilege",
            "SeAssignPrimaryTokenPrivilege",
            "SeIncreaseQuotaPrivilege",
        ] {
            let _ = enable_token_privilege_on(token, priv_name);
        }
    }

    fn enable_token_privilege(name: &str) -> bool {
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
            let enabled = enable_token_privilege_on(token, name);
            CloseHandle(token);
            enabled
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
        install_protected_helper_copy_with_record(source_exe, source_exe, HELPER_APP_VERSION)
    }

    fn install_protected_helper_copy_with_record(
        source_exe: &Path,
        recorded_client_exe: &Path,
        helper_version: &str,
    ) -> Result<PathBuf, String> {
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
        let canonical_client = std::fs::canonicalize(recorded_client_exe)
            .unwrap_or_else(|_| recorded_client_exe.to_path_buf());
        let record = ProtectedInstallRecord {
            client_exe_path: normalize_win_path(&canonical_client),
            helper_version: helper_version.to_owned(),
        };
        let record_bytes = serde_json::to_vec(&record)
            .map_err(|e| format!("encode install record failed: {e}"))?;
        write_protected_file_bytes(&dir, &protected_install_record_path(), &record_bytes)?;

        Ok(dest)
    }

    /// Refreshes and restarts `UnbezelInputService` after a signed silent update without ever
    /// executing a binary from a user-writable custom install directory as `LocalSystem`.
    pub fn refresh_service_from_verified_binary(
        verified_binary: &Path,
        target_client_exe: &Path,
        new_version: &str,
    ) -> Result<(), String> {
        if !is_process_elevated() {
            return Err("刷新系统服务需要管理员/SYSTEM 权限".to_owned());
        }
        let staging_root = protected_update_staging_root();
        if !is_path_strictly_inside(verified_binary, &staging_root) {
            return Err("已校验二进制不在受保护更新暂存目录内，已拒绝刷新系统服务".to_owned());
        }
        let verified_handle = open_no_reparse_handle(verified_binary, READ_CONTROL, false)?;
        if !is_file_handle_owned_by_admin_or_system(verified_handle.0) {
            return Err("已校验二进制属主非 Administrators/SYSTEM，已拒绝刷新系统服务".to_owned());
        }
        drop(verified_handle);

        let target_clean = normalize_win_path(
            &std::fs::canonicalize(target_client_exe)
                .unwrap_or_else(|_| target_client_exe.to_path_buf()),
        );
        let sys_drive = system_drive_prefix();
        let service_runner_exe = if is_admin_protected_install_path(&target_clean, &sys_drive) {
            PathBuf::from(&target_clean)
        } else {
            // Custom user-writable install directory: copy the already-verified binary directly
            // from Admin+SYSTEM-only staging into `%ProgramData%\Unbezel\elevated\unbezel-helper.exe`
            // and record `target_client_exe` so `LocalSystem` never executes from the custom dir.
            install_protected_helper_copy_with_record(
                verified_binary,
                target_client_exe,
                new_version,
            )?
        };

        let status = Command::new(&service_runner_exe)
            .arg("--ensure-windows-service")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|e| format!("刷新 UnbezelInputService 失败: {e}"))?;
        if !status.success() {
            return Err(format!(
                "刷新 UnbezelInputService 返回非零退出码: {:?}",
                status.code()
            ));
        }
        Ok(())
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

    /// Returns `true` iff the kernel object referenced by `handle` (e.g., the service Named Pipe)
    /// is owned by `NT AUTHORITY\SYSTEM` (`S-1-5-18`), preventing any non-SYSTEM process from
    /// squatting on the service pipe name.
    fn is_handle_owned_by_system(handle: HANDLE) -> bool {
        // SAFETY: Read-only Win32 `GetSecurityInfo(OWNER_SECURITY_INFORMATION)` + `ConvertSidToStringSidW`.
        unsafe {
            let mut owner_sid: PSID = ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            let status = GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &raw mut owner_sid,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut sd,
            );
            if status != NO_ERROR || owner_sid.is_null() {
                if !sd.is_null() {
                    LocalFree(sd);
                }
                return false;
            }
            let mut sid_w: *mut u16 = ptr::null_mut();
            let ok = ConvertSidToStringSidW(owner_sid, &raw mut sid_w) != 0 && !sid_w.is_null();
            let is_system = if ok {
                let mut len = 0usize;
                while *sid_w.add(len) != 0 && len < 64 {
                    len += 1;
                }
                let sid = String::from_utf16_lossy(std::slice::from_raw_parts(sid_w, len));
                LocalFree(sid_w.cast());
                sid == "S-1-5-18"
            } else {
                false
            };
            if !sd.is_null() {
                LocalFree(sd);
            }
            is_system
        }
    }

    /// Queries SCM for `UnbezelInputService` without spawning any subprocesses.
    /// Returns `(service_installed, service_running)`.
    pub fn query_windows_service_status() -> (bool, bool) {
        let svc_w = to_wide_nul(ELEVATED_SERVICE_NAME);
        // SAFETY: Read-only SCM query with `SC_MANAGER_CONNECT` + `SERVICE_QUERY_STATUS`.
        unsafe {
            let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return (false, false);
            }
            let svc = OpenServiceW(scm, svc_w.as_ptr(), SERVICE_QUERY_STATUS);
            if svc.is_null() {
                CloseServiceHandle(scm);
                return (false, false);
            }
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            let running = QueryServiceStatus(svc, &raw mut status) != 0
                && status.dwCurrentState == SERVICE_RUNNING;
            CloseServiceHandle(svc);
            CloseServiceHandle(scm);
            (true, running)
        }
    }

    /// Stops `UnbezelInputService` via SCM and waits up to `max_wait` for `SERVICE_STOPPED`.
    pub fn stop_windows_service_and_wait(max_wait: Duration) -> bool {
        let svc_w = to_wide_nul(ELEVATED_SERVICE_NAME);
        let deadline = Instant::now() + max_wait;
        // SAFETY: Connects to local SCM to request a clean stop of `UnbezelInputService`.
        unsafe {
            let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return false;
            }
            let svc = OpenServiceW(scm, svc_w.as_ptr(), SERVICE_STOP | SERVICE_QUERY_STATUS);
            if svc.is_null() {
                CloseServiceHandle(scm);
                return true;
            }
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            if QueryServiceStatus(svc, &raw mut status) != 0
                && status.dwCurrentState == SERVICE_STOPPED
            {
                CloseServiceHandle(svc);
                CloseServiceHandle(scm);
                return true;
            }
            let _ = ControlService(svc, SERVICE_CONTROL_STOP, &raw mut status);
            let mut stopped = false;
            while Instant::now() < deadline {
                if QueryServiceStatus(svc, &raw mut status) != 0
                    && status.dwCurrentState == SERVICE_STOPPED
                {
                    stopped = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            CloseServiceHandle(svc);
            CloseServiceHandle(scm);
            stopped
        }
    }

    /// Starts `UnbezelInputService` via SCM and waits up to `max_wait` for `SERVICE_RUNNING`.
    pub fn start_windows_service_and_wait(max_wait: Duration) -> bool {
        let svc_w = to_wide_nul(ELEVATED_SERVICE_NAME);
        let deadline = Instant::now() + max_wait;
        // SAFETY: Connects to local SCM to start `UnbezelInputService`.
        unsafe {
            let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
            if scm.is_null() {
                return false;
            }
            let svc = OpenServiceW(scm, svc_w.as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS);
            if svc.is_null() {
                CloseServiceHandle(scm);
                return false;
            }
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            while QueryServiceStatus(svc, &raw mut status) != 0
                && status.dwCurrentState == SERVICE_STOP_PENDING
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(80));
            }
            if QueryServiceStatus(svc, &raw mut status) != 0
                && status.dwCurrentState == SERVICE_RUNNING
            {
                CloseServiceHandle(svc);
                CloseServiceHandle(scm);
                return true;
            }
            let _ = StartServiceW(svc, 0, ptr::null());
            let mut running = false;
            while Instant::now() < deadline {
                if QueryServiceStatus(svc, &raw mut status) != 0
                    && status.dwCurrentState == SERVICE_RUNNING
                {
                    running = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            CloseServiceHandle(svc);
            CloseServiceHandle(scm);
            running
        }
    }

    /// Triggers a single UAC prompt to install/repair and start `UnbezelInputService` (`LocalSystem`).
    pub fn trigger_ensure_windows_service_uac() -> Result<(), String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("resolve current executable failed: {e}"))?;
        shell_execute_runas_and_wait(&exe, "--ensure-windows-service")
    }

    /// Triggers a single UAC prompt to stop and uninstall `UnbezelInputService` (and any legacy tasks).
    pub fn trigger_remove_windows_service_uac() -> Result<(), String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("resolve current executable failed: {e}"))?;
        let args = match current_user_sid() {
            Ok(sid) => format!("--remove-windows-service --user-sid {sid}"),
            Err(_) => "--remove-windows-service".to_owned(),
        };
        shell_execute_runas_and_wait(&exe, &args)
    }

    /// Launches an executable with UAC elevation (`runas`) without waiting for completion.
    /// Used by the self-updater when running a `perMachine` Inno Setup installer or elevated applier.
    pub fn shell_execute_runas_detached(exe: &Path, args: &str) -> Result<(), String> {
        let verb = to_wide_nul("runas");
        let file = to_wide_nul(&exe.to_string_lossy());
        let params = to_wide_nul(args);
        // SAFETY: Standard Win32 `ShellExecuteExW` launching `exe` with `runas` verb.
        unsafe {
            let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
            sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
            sei.lpVerb = verb.as_ptr();
            sei.lpFile = file.as_ptr();
            sei.lpParameters = params.as_ptr();
            sei.nShow = SW_HIDE;
            if ShellExecuteExW(&raw mut sei) == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_CANCELLED.cast_signed()) {
                    return Err("已取消 UAC 管理员授权".to_owned());
                }
                return Err(format!("启动管理员更新程序失败：{err}"));
            }
        }
        Ok(())
    }

    /// Admin-only directory inside `<SystemDrive>\ProgramData\Unbezel\elevated\update-staging`
    /// where `LocalSystem` copies and verifies signed update payloads before applying them.
    pub fn protected_update_staging_root() -> PathBuf {
        protected_helper_dir().join("update-staging")
    }

    fn is_file_handle_owned_by_admin_or_system(handle: HANDLE) -> bool {
        // SAFETY: Read-only Win32 `GetSecurityInfo(SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION)`.
        unsafe {
            let mut owner_sid: PSID = ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            let status = GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &raw mut owner_sid,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut sd,
            );
            if status != NO_ERROR || owner_sid.is_null() {
                if !sd.is_null() {
                    LocalFree(sd);
                }
                return false;
            }
            let mut sid_str_ptr: *mut u16 = ptr::null_mut();
            let ok = ConvertSidToStringSidW(owner_sid, &raw mut sid_str_ptr) != 0
                && !sid_str_ptr.is_null();
            let trusted = if ok {
                let mut len = 0usize;
                while *sid_str_ptr.add(len) != 0 && len < 128 {
                    len += 1;
                }
                let sid_str = String::from_utf16_lossy(std::slice::from_raw_parts(sid_str_ptr, len));
                LocalFree(sid_str_ptr.cast());
                // `NT AUTHORITY\SYSTEM` (`S-1-5-18`) or `BUILTIN\Administrators` (`S-1-5-32-544`).
                sid_str.eq_ignore_ascii_case("S-1-5-18")
                    || sid_str.eq_ignore_ascii_case("S-1-5-32-544")
            } else {
                false
            };
            if !sd.is_null() {
                LocalFree(sd);
            }
            trusted
        }
    }

    fn is_path_strictly_inside(path: &Path, root: &Path) -> bool {
        let p = normalize_win_path(&std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
        let mut r = normalize_win_path(&std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
        if !r.ends_with('\\') {
            r.push('\\');
        }
        p.starts_with(&r) && p.len() > r.len()
    }

    fn cleanup_stale_update_staging() {
        let root = protected_update_staging_root();
        let Ok(entries) = std::fs::read_dir(&root) else {
            return;
        };
        let current_exe = std::env::current_exe().ok();
        for entry in entries.flatten() {
            let path = entry.path();
            if current_exe
                .as_ref()
                .is_some_and(|exe| is_path_strictly_inside(exe, &path))
            {
                continue;
            }
            let _ = std::fs::remove_dir_all(&path);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn relaunch_via_user_session_token(exe: &Path, preferred_session_id: Option<u32>) -> bool {
        type CreateEnvFn =
            unsafe extern "system" fn(*mut *mut std::ffi::c_void, HANDLE, i32) -> i32;
        type DestroyEnvFn = unsafe extern "system" fn(*mut std::ffi::c_void) -> i32;

        let _ = enable_token_privilege("SeTcbPrivilege");
        let _ = enable_token_privilege("SeAssignPrimaryTokenPrivilege");
        let _ = enable_token_privilege("SeIncreaseQuotaPrivilege");

        // SAFETY: Uses Win32 `WTSQueryUserToken` + `userenv.dll!CreateEnvironmentBlock` +
        // `CreateProcessAsUserW` from `LocalSystem` to start the updated GUI cleanly in the
        // logged-in desktop user's Medium-IL token and user environment (`USERPROFILE`/`APPDATA`).
        unsafe {
            let mut session_id = preferred_session_id.unwrap_or(u32::MAX);
            if session_id == u32::MAX {
                session_id = WTSGetActiveConsoleSessionId();
            }
            if session_id == u32::MAX {
                return false;
            }

            let mut user_tok: HANDLE = ptr::null_mut();
            if WTSQueryUserToken(session_id, &raw mut user_tok) == 0 || user_tok.is_null() {
                // Retry active console session if the caller's session changed during update.
                let active_sid = WTSGetActiveConsoleSessionId();
                if active_sid == u32::MAX
                    || active_sid == session_id
                    || WTSQueryUserToken(active_sid, &raw mut user_tok) == 0
                    || user_tok.is_null()
                {
                    return false;
                }
            }
            let user_tok_guard = ScopedHandle(user_tok);

            let mut primary_tok: HANDLE = ptr::null_mut();
            if DuplicateTokenEx(
                user_tok_guard.0,
                TOKEN_ALL_ACCESS,
                ptr::null(),
                SecurityImpersonation,
                TokenPrimary,
                &raw mut primary_tok,
            ) == 0
                || primary_tok.is_null()
            {
                return false;
            }
            let primary_guard = ScopedHandle(primary_tok);

            // Build the real user's environment block so `USERPROFILE`/`APPDATA` do not inherit SYSTEM.
            let mut userenv_dll = to_wide_nul("userenv.dll");
            let userenv_mod = LoadLibraryW(userenv_dll.as_mut_ptr());
            let mut env_block: *mut std::ffi::c_void = ptr::null_mut();
            let destroy_env: Option<DestroyEnvFn> = if userenv_mod.is_null() {
                None
            } else {
                let create_fn =
                    GetProcAddress(userenv_mod, c"CreateEnvironmentBlock".as_ptr().cast());
                let destroy_fn =
                    GetProcAddress(userenv_mod, c"DestroyEnvironmentBlock".as_ptr().cast());
                if let Some(cf) = create_fn {
                    let create_env: CreateEnvFn = std::mem::transmute(cf);
                    if create_env(&raw mut env_block, primary_guard.0, 0) == 0 {
                        env_block = ptr::null_mut();
                    }
                }
                destroy_fn.map(|df| std::mem::transmute::<_, DestroyEnvFn>(df))
            };

            let exe_clean = exe
                .to_string_lossy()
                .strip_prefix(r"\\?\")
                .unwrap_or(&exe.to_string_lossy())
                .to_owned();
            let mut cmdline_w = to_wide_nul(&format!("\"{exe_clean}\" --cleanup-old"));
            let work_dir_w = exe.parent().map(|p| {
                let s = p.to_string_lossy();
                to_wide_nul(s.strip_prefix(r"\\?\").unwrap_or(&s))
            });
            let mut desktop_w = to_wide_nul(r"winsta0\default");

            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = desktop_w.as_mut_ptr();
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let flags = if env_block.is_null() {
                0
            } else {
                CREATE_UNICODE_ENVIRONMENT
            };

            let ok = CreateProcessAsUserW(
                primary_guard.0,
                ptr::null(),
                cmdline_w.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                flags,
                env_block.cast_const(),
                work_dir_w.as_ref().map_or(ptr::null(), Vec::as_ptr),
                &raw const si,
                &raw mut pi,
            );
            if !env_block.is_null()
                && let Some(destroy) = destroy_env
            {
                let _ = destroy(env_block);
            }
            if !userenv_mod.is_null() {
                FreeLibrary(userenv_mod);
            }
            if ok != 0 {
                if !pi.hThread.is_null() {
                    CloseHandle(pi.hThread);
                }
                if !pi.hProcess.is_null() {
                    CloseHandle(pi.hProcess);
                }
                true
            } else {
                append_service_diag_log(
                    "update",
                    &format!(
                        "CreateProcessAsUserW relaunch failed (session={session_id}): {}",
                        io::Error::last_os_error()
                    ),
                );
                false
            }
        }
    }

    /// Relaunches `exe` in the interactive desktop user's non-elevated Medium-IL session.
    ///
    /// When invoked from `LocalSystem` (e.g. after a zero-UAC signed service update), spawns the
    /// GUI using `WTSQueryUserToken` + `CreateEnvironmentBlock` + `CreateProcessAsUserW` on
    /// `winsta0\default`; when invoked from an Administrator UAC process, falls back to
    /// `explorer.exe` de-elevation.
    pub fn relaunch_deelevated_in_session(exe: &Path, session_id: Option<u32>) {
        if relaunch_via_user_session_token(exe, session_id) {
            return;
        }
        relaunch_deelevated(exe);
    }

    /// Relaunches `exe` in the interactive desktop user's non-elevated Medium-IL session when the
    /// current process is elevated (using `explorer.exe`), preserving Windows Explorer OLE
    /// drag-and-drop into the Coffee Table and remote viewer.
    pub fn relaunch_deelevated(exe: &Path) {
        if is_process_elevated() {
            let explorer = windows_dir().join("explorer.exe");
            let _ = Command::new(explorer)
                .arg(exe)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        } else {
            let _ = Command::new(exe).arg("--cleanup-old").spawn();
        }
    }

    /// Runs inside `--ensure-windows-service` (invoked elevated by Inno Setup postinstall,
    /// elevated self-update, or Settings UAC):
    /// 1. Ensures `SoftwareSASGeneration = 3` so `Ctrl+Alt+Del` (`SendSAS`) works natively.
    /// 2. Selects a strictly Admin-protected service binary path:
    ///    - If `current_exe` already resides under `Program Files` / `ProgramData\Unbezel\elevated`,
    ///      registers it directly (single binary, zero version drift).
    ///    - Otherwise copies into Admin+SYSTEM-only `%ProgramData%\Unbezel\elevated\unbezel-helper.exe`
    ///      so `LocalSystem` never executes a user-writable file.
    /// 3. Creates or updates `UnbezelInputService` (`obj= LocalSystem`, `start= auto`, automatic
    ///    crash recovery) and starts it immediately.
    #[allow(clippy::too_many_lines)]
    pub fn run_ensure_windows_service_cli() -> i32 {
        let err_path = op_error_file_path();
        let _ = std::fs::remove_file(&err_path);

        if !is_process_elevated() {
            write_diag_error_file(&err_path, "service setup process is not elevated");
            return 2;
        }
        let _ = enable_token_privilege("SeTakeOwnershipPrivilege");
        let _ = enable_token_privilege("SeRestorePrivilege");

        let exe_raw = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                write_diag_error_file(&err_path, &format!("current_exe: {e}"));
                return 4;
            }
        };
        let exe_canon = std::fs::canonicalize(&exe_raw).unwrap_or(exe_raw);
        let exe_str_clean = exe_canon
            .to_string_lossy()
            .strip_prefix(r"\\?\")
            .unwrap_or(&exe_canon.to_string_lossy())
            .to_owned();
        let sys_drive = system_drive_prefix();

        let service_exe_path = if is_admin_protected_install_path(&exe_str_clean, &sys_drive) {
            let p = PathBuf::from(&exe_str_clean);
            if !same_executable_path(&p, &protected_helper_exe_path()) {
                // Clear any stale portable-mode helper copy/record so only the Program Files binary is trusted.
                let _ = std::fs::remove_file(protected_install_record_path());
                let _ = std::fs::remove_file(protected_helper_exe_path());
            }
            p
        } else {
            match install_protected_helper_copy(&exe_canon) {
                Ok(p) => p,
                Err(e) => {
                    write_diag_error_file(
                        &err_path,
                        &format!("install_protected_helper_copy: {e}"),
                    );
                    return 5;
                }
            }
        };

        // Enable Software SAS (`Ctrl+Alt+Del`) policy for Services & Ease-of-Access.
        let _ = Command::new(reg_exe_path())
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "add",
                r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System",
                "/v",
                "SoftwareSASGeneration",
                "/t",
                "REG_DWORD",
                "/d",
                "3",
                "/f",
            ])
            .output();

        let svc_bin = format!("\"{}\" --windows-service", service_exe_path.display());
        let (installed, _) = query_windows_service_status();
        if installed {
            let _ = stop_windows_service_and_wait(Duration::from_secs(5));
        }
        let sc_verb = if installed { "config" } else { "create" };
        let sc_out = match Command::new(sc_exe_path())
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                sc_verb,
                ELEVATED_SERVICE_NAME,
                "binPath=",
                &svc_bin,
                "start=",
                "auto",
                "obj=",
                "LocalSystem",
                "DisplayName=",
                ELEVATED_SERVICE_DISPLAY_NAME,
            ])
            .output()
        {
            Ok(o) => o,
            Err(e) => {
                write_diag_error_file(&err_path, &format!("spawn sc.exe {sc_verb} failed: {e}"));
                return 6;
            }
        };
        if !sc_out.status.success() {
            let stderr = String::from_utf8_lossy(&sc_out.stderr);
            let stdout = String::from_utf8_lossy(&sc_out.stdout);
            let detail = if stderr.trim().is_empty() {
                stdout.trim().to_owned()
            } else {
                stderr.trim().to_owned()
            };
            write_diag_error_file(
                &err_path,
                &format!("sc {sc_verb} {ELEVATED_SERVICE_NAME} failed: {detail}"),
            );
            return 7;
        }

        let _ = Command::new(sc_exe_path())
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "description",
                ELEVATED_SERVICE_NAME,
                "Provides elevated LocalSystem remote input and UAC Secure Desktop support for Unbezel while keeping the GUI non-elevated.",
            ])
            .output();
        let _ = Command::new(sc_exe_path())
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "failure",
                ELEVATED_SERVICE_NAME,
                "reset=",
                "60",
                "actions=",
                "restart/1000/restart/2000/restart/5000",
            ])
            .output();

        if !start_windows_service_and_wait(Duration::from_secs(6)) {
            write_diag_error_file(
                &err_path,
                "UnbezelInputService registered but did not reach SERVICE_RUNNING within 6s",
            );
            return 8;
        }
        0
    }

    /// Runs inside `--remove-windows-service` (invoked elevated by uninstaller or Settings UI):
    /// stops and deletes `UnbezelInputService`, cleans up any legacy per-SID scheduled tasks,
    /// and removes `%ProgramData%\Unbezel\elevated` helper artifacts.
    pub fn run_remove_windows_service_cli() -> i32 {
        let err_path = op_error_file_path();
        let _ = std::fs::remove_file(&err_path);

        if !is_process_elevated() {
            write_diag_error_file(&err_path, "service removal process is not elevated");
            return 2;
        }

        let _ = stop_windows_service_and_wait(Duration::from_secs(5));
        let (installed, _) = query_windows_service_status();
        if installed {
            let del_out = Command::new(sc_exe_path())
                .creation_flags(CREATE_NO_WINDOW)
                .args(["delete", ELEVATED_SERVICE_NAME])
                .output();
            if let Ok(o) = del_out
                && !o.status.success()
            {
                let stdout = String::from_utf8_lossy(&o.stdout);
                let stderr = String::from_utf8_lossy(&o.stderr);
                let detail = if stderr.trim().is_empty() {
                    stdout.trim().to_owned()
                } else {
                    stderr.trim().to_owned()
                };
                write_diag_error_file(
                    &err_path,
                    &format!("sc delete {ELEVATED_SERVICE_NAME} failed: {detail}"),
                );
                return 3;
            }
        }

        // Also clean up any legacy per-SID or global scheduled task if present.
        if let Some(target_sid) = parse_requested_user_sid().or_else(|| current_user_sid().ok()) {
            let task_name = task_name_for_sid(&target_sid);
            let _ = Command::new(schtasks_exe_path())
                .args(["/Delete", "/F", "/TN", &task_name])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
        let _ = Command::new(schtasks_exe_path())
            .args(["/Delete", "/F", "/TN", super::ELEVATED_TASK_PREFIX])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let _ = std::fs::remove_file(protected_helper_exe_path());
        let _ = std::fs::remove_file(protected_install_record_path());
        0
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

    #[derive(Debug, Default)]
    struct PingAckState {
        completed: u64,
        last_failed: u64,
    }

    /// Non-blocking, deadline-bounded client communicating with either the persistent `LocalSystem`
    /// Session-N service agent or the legacy High-IL scheduled-task helper on a dedicated worker
    /// thread so `DeskHubRuntime` and GUI shutdown can never stall on pipe I/O.
    #[derive(Debug)]
    pub struct ElevatedPipeClient {
        queue_state: Arc<(Mutex<ClientQueueState>, Condvar)>,
        connected: Arc<AtomicBool>,
        pipe_cancel_lock: Arc<Mutex<isize>>,
        helper_failed_count: Arc<AtomicU64>,
        ping_ack: Arc<(Mutex<PingAckState>, Condvar)>,
        wake_sync_lock: Mutex<()>,
        server_pid: u32,
        wait_for_server_exit: bool,
        worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    #[derive(Debug)]
    pub enum ConnectElevatedError {
        /// The protected helper/service binary is installed but runs an older/incompatible version.
        Outdated(String),
        /// Any other connection, authentication, or task-scheduler error.
        Other(String),
    }

    impl ElevatedPipeClient {
        /// Connects directly to the persistent `LocalSystem` Session-N input agent
        /// (`\\.\pipe\unbezel-input-service-s{session_id}`) managed by `UnbezelInputService`.
        /// Zero UAC prompts and zero subprocess spawning.
        #[allow(clippy::too_many_lines)]
        pub fn connect_service(wait_timeout: Duration) -> Result<Arc<Self>, ConnectElevatedError> {
            let session_id = current_process_session_id().ok_or_else(|| {
                ConnectElevatedError::Other("无法获取当前 Windows 会话 ID".to_owned())
            })?;
            let pipe_name = service_pipe_name_for_session(session_id);
            let pipe_w = to_wide_nul(&pipe_name);
            let current_exe = std::env::current_exe().map_err(|e| {
                ConnectElevatedError::Other(format!("解析当前可执行文件路径失败: {e}"))
            })?;
            let protected_exe = protected_helper_exe_path();

            let deadline = Instant::now() + wait_timeout;
            let mut handle: HANDLE = INVALID_HANDLE_VALUE;
            let mut last_open_err: Option<io::Error> = None;
            loop {
                // SAFETY: Attempts to open the session-scoped overlapped service Named Pipe.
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
                if Instant::now() >= deadline {
                    break;
                }
                // SAFETY: Brief wait for the Session-N agent pipe instance to become ready.
                unsafe {
                    WaitNamedPipeW(pipe_w.as_ptr(), 50);
                }
                std::thread::sleep(Duration::from_millis(30));
            }

            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                let open_detail =
                    last_open_err.map_or_else(|| "unknown".to_owned(), |e| e.to_string());
                return Err(ConnectElevatedError::Other(format!(
                    "未连接到 Unbezel 系统输入服务（session={session_id}, open={open_detail}）"
                )));
            }

            // Mutual authentication (Client -> Server):
            // 1. Verify kernel-enforced pipe owner is `NT AUTHORITY\SYSTEM` (`S-1-5-18`), which no
            //    non-SYSTEM user process can forge.
            // 2. When `query_process_image_path` is readable (enabled by `service_agent_process_sddl`),
            //    also verify the server binary matches our own Admin-protected executable or helper copy.
            let mut server_pid = 0u32;
            // SAFETY: Queries server PID on the connected Named Pipe handle.
            let pid_ok = unsafe { GetNamedPipeServerProcessId(handle, &raw mut server_pid) != 0 };
            let pipe_is_system = is_handle_owned_by_system(handle);
            let path_matches = query_process_image_path(server_pid).map(|p| {
                same_executable_path(&p, &current_exe)
                    || same_executable_path(&p, &protected_exe)
            });
            let server_verified = pid_ok && pipe_is_system && path_matches.unwrap_or(true);
            if !server_verified {
                // SAFETY: Close unverified pipe handle immediately.
                unsafe {
                    CloseHandle(handle);
                }
                return Err(ConnectElevatedError::Other(
                    "系统输入服务身份校验失败（已拒绝连接）".to_owned(),
                ));
            }

            let mut pipe = OverlappedPipe::new(handle).map_err(|e| {
                ConnectElevatedError::Other(format!("初始化系统输入服务管道事件失败: {e}"))
            })?;
            let mut hs = [0u8; 5];
            hs[0..4].copy_from_slice(&HANDSHAKE_MAGIC);
            hs[4] = SERVICE_HANDSHAKE_VERSION;
            if let Err(e) = pipe.write_all_timeout(&hs, HANDSHAKE_IO_TIMEOUT_MS) {
                return Err(ConnectElevatedError::Other(format!(
                    "发送系统输入服务握手失败: {e}"
                )));
            }
            let mut ack_hdr = [0u8; 2];
            if let Err(e) = pipe.read_exact_timeout(&mut ack_hdr, HANDSHAKE_IO_TIMEOUT_MS) {
                return Err(ConnectElevatedError::Outdated(format!(
                    "系统输入服务协议不兼容或版本已过期（{e}），请在「系统权限」点击「更新服务」"
                )));
            }
            if ack_hdr[0] != HANDSHAKE_ACK_OK {
                return Err(ConnectElevatedError::Other(
                    "系统输入服务拒绝握手认证".to_owned(),
                ));
            }
            let ver_len = usize::from(ack_hdr[1]);
            if ver_len == 0 || ver_len > 64 {
                return Err(ConnectElevatedError::Outdated(
                    "系统输入服务版本信息异常，请在「系统权限」点击「更新服务」".to_owned(),
                ));
            }
            let mut ver_buf = vec![0u8; ver_len];
            if let Err(e) = pipe.read_exact_timeout(&mut ver_buf, HANDSHAKE_IO_TIMEOUT_MS) {
                return Err(ConnectElevatedError::Other(format!(
                    "读取系统输入服务版本信息失败: {e}"
                )));
            }
            let server_version = String::from_utf8_lossy(&ver_buf);
            if server_version != HELPER_APP_VERSION {
                return Err(ConnectElevatedError::Outdated(format!(
                    "系统输入服务版本已过期（服务 v{server_version}，当前应用 v{HELPER_APP_VERSION}），请在「系统权限」点击「更新服务」"
                )));
            }

            // Connect-time zero-delta SendInput self-test: proves the LocalSystem Session-N agent
            // can actually inject into the live interactive desktop before we route input through
            // it (preventing a broken service context from black-holing normal mouse/keyboard input).
            let mut probe_wire = Vec::with_capacity(16);
            let mut probe_buf = Vec::with_capacity(16);
            if encode_command(&ElevatedCommand::MoveDelta { dx: 0, dy: 0 }, &mut probe_buf).is_ok()
            {
                probe_wire.extend_from_slice(&probe_buf);
            }
            if encode_command(&ElevatedCommand::Ping, &mut probe_buf).is_ok() {
                probe_wire.extend_from_slice(&probe_buf);
            }
            if let Err(e) = pipe.write_all_timeout(&probe_wire, HANDSHAKE_IO_TIMEOUT_MS) {
                return Err(ConnectElevatedError::Other(format!(
                    "系统输入服务自检发送失败（已回退普通模式）：{e}"
                )));
            }
            let mut pong = [0u8; 9];
            if let Err(e) = pipe.read_exact_timeout(&mut pong, HANDSHAKE_IO_TIMEOUT_MS) {
                return Err(ConnectElevatedError::Other(format!(
                    "系统输入服务自检响应超时（已回退普通模式）：{e}"
                )));
            }
            if pong[0] != PING_ACK_BYTE {
                return Err(ConnectElevatedError::Other(
                    "系统输入服务自检响应异常（已回退普通模式）".to_owned(),
                ));
            }
            let probe_failed = u64::from_le_bytes([
                pong[1], pong[2], pong[3], pong[4], pong[5], pong[6], pong[7], pong[8],
            ]);
            if probe_failed > 0 {
                if encode_command(&ElevatedCommand::Shutdown, &mut probe_buf).is_ok() {
                    let _ = pipe.write_all_timeout(&probe_buf, 200);
                }
                return Err(ConnectElevatedError::Other(format!(
                    "系统输入服务 SendInput 自检失败（failed={probe_failed}），已自动回退普通模式"
                )));
            }

            Self::spawn_worker_client(pipe, server_pid, false)
        }

        fn spawn_worker_client(
            pipe: OverlappedPipe,
            server_pid: u32,
            wait_for_server_exit: bool,
        ) -> Result<Arc<Self>, ConnectElevatedError> {
            let queue_state = Arc::new((Mutex::new(ClientQueueState::new()), Condvar::new()));
            let connected = Arc::new(AtomicBool::new(true));
            let pipe_cancel_lock = Arc::new(Mutex::new(pipe.raw_handle_isize()));
            let helper_failed_count = Arc::new(AtomicU64::new(0));
            let ping_ack = Arc::new((Mutex::new(PingAckState::default()), Condvar::new()));

            let worker_q = Arc::clone(&queue_state);
            let worker_conn = Arc::clone(&connected);
            let worker_cancel = Arc::clone(&pipe_cancel_lock);
            let worker_failed = Arc::clone(&helper_failed_count);
            let worker_ping_ack = Arc::clone(&ping_ack);
            let worker_handle = std::thread::Builder::new()
                .name("unbezel-elevated-pipe-client".to_owned())
                .spawn(move || {
                    run_client_worker(
                        pipe,
                        &worker_q,
                        &worker_conn,
                        &worker_cancel,
                        &worker_failed,
                        &worker_ping_ack,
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
                ping_ack,
                wake_sync_lock: Mutex::new(()),
                server_pid,
                wait_for_server_exit,
                worker: Mutex::new(Some(worker_handle)),
            }))
        }

        /// Launches the legacy per-SID High-IL helper via Task Scheduler (zero UAC) and completes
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

            Self::spawn_worker_client(pipe, server_pid, true)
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

        fn sync_ping_until(&self, deadline: Instant) -> Result<u64, String> {
            let (ack_lock, ack_cvar) = &*self.ping_ack;
            let baseline = ack_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .completed;
            self.send(&ElevatedCommand::Ping)?;
            let mut guard = ack_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if guard.completed > baseline {
                    return Ok(guard.last_failed);
                }
                if !self.is_connected() {
                    return Err("elevated helper pipe disconnected before ping ack".to_owned());
                }
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err("elevated helper wake nudge confirmation timed out".to_owned());
                };
                let (next_guard, wait_res) = ack_cvar
                    .wait_timeout(guard, rem)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard = next_guard;
                if guard.completed > baseline {
                    return Ok(guard.last_failed);
                }
                if wait_res.timed_out() {
                    return Err("elevated helper wake nudge confirmation timed out".to_owned());
                }
            }
        }

        /// Executes an atomic zero-net-displacement wake nudge on the helper's active input desktop
        /// and waits up to `timeout` for a synchronous `Ping` barrier confirming execution.
        ///
        /// Returns `Ok(failed_delta)` (`0` means confirmed injection success; `> 0` means the
        /// helper's `SendInput`/`GetCursorPos` failed on the active desktop).
        pub fn send_wake_nudge_verified(&self, timeout: Duration) -> Result<u64, String> {
            let _sync = self
                .wake_sync_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let deadline = Instant::now() + timeout;
            // Snapshot exact baseline failure count after flushing earlier queued commands.
            let before_failed = self.sync_ping_until(deadline)?;
            self.send(&ElevatedCommand::WakeNudge)?;
            let after_failed = self.sync_ping_until(deadline)?;
            Ok(after_failed.saturating_sub(before_failed))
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
            if wait_timeout.is_zero() || self.server_pid == 0 || !self.wait_for_server_exit {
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
        ping_ack: &(Mutex<PingAckState>, Condvar),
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
                    if !guard.shutdown && last_ping_at.elapsed() >= Duration::from_secs(3) {
                        break Some(ElevatedCommand::Ping);
                    }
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
                let (ack_lock, ack_cvar) = ping_ack;
                let mut ack = ack_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                ack.completed = ack.completed.saturating_add(1);
                ack.last_failed = failed;
                ack_cvar.notify_all();
            }
            if matches!(cmd, ElevatedCommand::Shutdown) {
                break;
            }
        }

        // Wake any synchronous ping waiters immediately if the worker terminates or disconnects.
        connected.store(false, Ordering::Release);
        {
            let (ack_lock, ack_cvar) = ping_ack;
            let _ack = ack_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ack_cvar.notify_all();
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

        serve_elevated_command_loop(&mut pipe, client_pid, None);
        // SAFETY: Clean disconnect before overlapped pipe handle drops.
        unsafe {
            DisconnectNamedPipe(pipe.handle);
        }
        0
    }

    /// Serves a single authenticated Named Pipe client until `Shutdown`, pipe EOF, client exit,
    /// or `external_stop_event` is signaled. Always releases all held synthetic keys/buttons and
    /// joins its watchdog thread before returning.
    #[allow(clippy::too_many_lines)]
    fn serve_elevated_command_loop(
        pipe: &mut OverlappedPipe,
        client_pid: u32,
        external_stop_event: Option<HANDLE>,
    ) {
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let server_pipe_cancel = Arc::new(Mutex::new(pipe.raw_handle_isize()));
        // Manual-reset event signaled when the main command loop exits so the watchdog thread
        // terminates cleanly without leaking handles or threads across reconnects.
        // SAFETY: Creates an unnamed manual-reset event owned by this scope.
        let conn_done_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        let conn_done_raw = conn_done_event as isize;
        let ext_stop_raw = external_stop_event.map_or(0isize, |h| h as isize);

        let watchdog = {
            let flag = Arc::clone(&shutdown_requested);
            let cancel_slot = Arc::clone(&server_pipe_cancel);
            std::thread::Builder::new()
                .name("unbezel-elevated-watchdog".to_owned())
                .spawn(move || {
                    // SAFETY: Waits on client process exit, connection-done event, and optional
                    // service stop event, cancelling server pipe I/O immediately on client exit or stop.
                    unsafe {
                        let proc = OpenProcess(PROCESS_SYNCHRONIZE, 0, client_pid);
                        let mut handles: [HANDLE; 3] = [ptr::null_mut(); 3];
                        let mut count = 0u32;
                        let done_idx = if conn_done_raw != 0 {
                            let idx = count;
                            handles[count as usize] = conn_done_raw as HANDLE;
                            count += 1;
                            Some(idx)
                        } else {
                            None
                        };
                        if !proc.is_null() {
                            handles[count as usize] = proc;
                            count += 1;
                        }
                        if ext_stop_raw != 0 {
                            handles[count as usize] = ext_stop_raw as HANDLE;
                            count += 1;
                        }
                        let mut triggered_cancel = false;
                        if count > 0 {
                            let wait =
                                WaitForMultipleObjects(count, handles.as_ptr(), 0, u32::MAX);
                            let signalled_idx = wait.wrapping_sub(WAIT_OBJECT_0);
                            if done_idx != Some(signalled_idx) {
                                triggered_cancel = true;
                            }
                        }
                        if !proc.is_null() {
                            CloseHandle(proc);
                        }
                        if triggered_cancel {
                            flag.store(true, Ordering::Release);
                            let guard = cancel_slot
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if *guard != 0 {
                                CancelIoEx(*guard as HANDLE, ptr::null());
                            }
                        }
                    }
                })
                .ok()
        };

        let mut failed_inputs: u64 = 0;
        let mut dispatcher = DesktopInputDispatcher::new();

        loop {
            if shutdown_requested.load(Ordering::Acquire) {
                break;
            }
            let cmd = {
                let mut reader = TimeoutReader {
                    pipe,
                    timeout_ms: u32::MAX,
                };
                match read_command(&mut reader) {
                    Ok(c) => c,
                    Err(_) => break,
                }
            };
            match cmd {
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
                input_cmd => {
                    let failed = dispatcher.dispatch(input_cmd);
                    failed_inputs = failed_inputs.saturating_add(failed);
                }
            }
        }

        {
            let mut cancel_guard = server_pipe_cancel
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *cancel_guard = 0;
        }
        if !conn_done_event.is_null() {
            // SAFETY: Signals watchdog thread to exit cleanly before handle close.
            unsafe {
                SetEvent(conn_done_event);
            }
        }
        if let Some(handle) = watchdog {
            let _ = handle.join();
        }
        if !conn_done_event.is_null() {
            // SAFETY: Watchdog thread has joined; safe to close event handle.
            unsafe {
                CloseHandle(conn_done_event);
            }
        }
        dispatcher.shutdown();
    }

    fn is_stop_event_signaled(stop_event: Option<HANDLE>) -> bool {
        let Some(h) = stop_event else {
            return false;
        };
        // SAFETY: Zero-timeout poll of an owned manual-reset stop event handle.
        unsafe { WaitForSingleObject(h, 0) == WAIT_OBJECT_0 }
    }

    fn wait_connect_with_stop(pipe: &OverlappedPipe, stop_event: Option<HANDLE>) -> bool {
        // SAFETY: Overlapped `ConnectNamedPipe` wait interruptible by `stop_event`.
        unsafe {
            ResetEvent(pipe.event);
            let mut ov: OVERLAPPED = std::mem::zeroed();
            ov.hEvent = pipe.event;
            let ok = ConnectNamedPipe(pipe.handle, &raw mut ov);
            if ok != 0 {
                return true;
            }
            match io::Error::last_os_error().raw_os_error() {
                Some(c) if c == ERROR_PIPE_CONNECTED.cast_signed() => true,
                Some(c) if c == ERROR_IO_PENDING.cast_signed() => {
                    let connected = if let Some(stop_h) = stop_event {
                        let handles = [pipe.event, stop_h];
                        let wait = WaitForMultipleObjects(2, handles.as_ptr(), 0, u32::MAX);
                        wait == WAIT_OBJECT_0
                    } else {
                        WaitForSingleObject(pipe.event, u32::MAX) == WAIT_OBJECT_0
                    };
                    if connected {
                        let mut ignored = 0u32;
                        GetOverlappedResult(pipe.handle, &raw const ov, &raw mut ignored, 0) != 0
                    } else {
                        CancelIoEx(pipe.handle, &raw const ov);
                        let mut ignored = 0u32;
                        if GetOverlappedResult(pipe.handle, &raw const ov, &raw mut ignored, 1) != 0
                        {
                            DisconnectNamedPipe(pipe.handle);
                        }
                        false
                    }
                }
                _ => false,
            }
        }
    }

    fn verify_service_pipe_client(
        pipe_handle: HANDLE,
        expected_session_id: u32,
        self_exe: &Path,
    ) -> Option<u32> {
        let mut client_pid = 0u32;
        // SAFETY: Queries client PID of the connected Named Pipe handle.
        if unsafe { GetNamedPipeClientProcessId(pipe_handle, &raw mut client_pid) } == 0
            || client_pid == 0
        {
            return None;
        }
        // Must belong to the exact same interactive desktop session.
        if process_session_id(client_pid) != Some(expected_session_id) {
            return None;
        }
        let client_path = query_process_image_path(client_pid)?;
        let authorized = same_executable_path(&client_path, self_exe)
            || read_protected_install_record().is_some_and(|rec| {
                same_executable_path(&client_path, Path::new(&rec.client_exe_path))
            });
        authorized.then_some(client_pid)
    }

    /// Persistent `LocalSystem` Session-N input agent spawned by Session-0 `UnbezelInputService`
    /// (`unbezel-app.exe --elevated-input-agent`). Serves `\\.\pipe\unbezel-input-service-s{sid}`
    /// across GUI reconnects until `Global\UnbezelInputAgentStop-s{sid}` is signaled.
    ///
    /// Note: intentionally avoids calling `SetProcessDpiAwarenessContext` on the pipe-serving main
    /// thread before desktop binding; each dedicated input worker thread binds its active desktop
    /// via `SetThreadDesktop` FIRST and then calls `SetThreadDpiAwarenessContext(PER_MONITOR_AWARE_V2)`.
    #[allow(clippy::too_many_lines)]
    pub fn run_elevated_input_agent() -> i32 {
        if !is_process_elevated() {
            append_service_diag_log("agent", "refusing to start: process is not elevated");
            return 2;
        }
        let Some(session_id) = current_process_session_id() else {
            append_service_diag_log("agent", "failed to query current session id");
            return 3;
        };
        let Ok(self_exe) = std::env::current_exe() else {
            append_service_diag_log("agent", "failed to resolve current_exe");
            return 4;
        };
        let init_desk = query_active_input_desktop_name().unwrap_or_else(|| "<unavailable>".into());
        append_service_diag_log(
            "agent",
            &format!(
                "started session={session_id} initial_desktop={init_desk} exe={}",
                self_exe.display()
            ),
        );

        // Open the named stop event created by Session-0 `UnbezelInputService` (if present).
        let stop_event_name_w = to_wide_nul(&service_agent_stop_event_name(session_id));
        // SAFETY: Opens existing synchronization stop event for graceful shutdown.
        let stop_handle_raw = unsafe {
            OpenEventW(
                PROCESS_SYNCHRONIZE,
                0,
                stop_event_name_w.as_ptr(),
            )
        };
        let stop_guard = if stop_handle_raw.is_null() {
            None
        } else {
            Some(ScopedHandle(stop_handle_raw))
        };
        let stop_event = stop_guard.as_ref().map(|g| g.0);
        let stop_event_raw = stop_event.map_or(0isize, |h| h as isize);

        // Spawn the dedicated read-only Secure Desktop (`WinSta0\Winlogon`) capture pipe server
        // alongside the input pipe so large BGRA frames never head-of-line block low-latency
        // mouse/keyboard input.
        cleanup_stale_update_staging();
        let capture_server_handle = {
            let cap_exe = self_exe.clone();
            std::thread::Builder::new()
                .name("unbezel-elevated-capture-server".to_owned())
                .spawn(move || {
                    run_elevated_capture_server(session_id, &cap_exe, stop_event_raw);
                })
                .ok()
        };
        let update_server_handle = {
            let upd_exe = self_exe.clone();
            std::thread::Builder::new()
                .name("unbezel-elevated-update-server".to_owned())
                .spawn(move || {
                    run_elevated_update_server(session_id, &upd_exe, stop_event_raw);
                })
                .ok()
        };

        let pipe_name = service_pipe_name_for_session(session_id);
        let pipe_w = to_wide_nul(&pipe_name);
        let sddl_w = to_wide_nul(service_pipe_sddl());

        // Retry briefly in case a previous Session-N agent is still tearing down its pipe instance.
        let mut raw_pipe: HANDLE = INVALID_HANDLE_VALUE;
        for _ in 0..20 {
            if is_stop_event_signaled(stop_event) {
                return 0;
            }
            // SAFETY: Creates the session-scoped SDDL-restricted overlapped Named Pipe.
            let h = unsafe {
                let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &raw mut sd,
                    ptr::null_mut(),
                ) == 0
                    || sd.is_null()
                {
                    return 5;
                }
                let sa = SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd,
                    bInheritHandle: 0,
                };
                let created = CreateNamedPipeW(
                    pipe_w.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    8192,
                    8192,
                    0,
                    &raw const sa,
                );
                LocalFree(sd);
                created
            };
            if h != INVALID_HANDLE_VALUE && !h.is_null() {
                raw_pipe = h;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if raw_pipe == INVALID_HANDLE_VALUE || raw_pipe.is_null() {
            return 6;
        }

        let Ok(mut pipe) = OverlappedPipe::new(raw_pipe) else {
            return 6;
        };

        let ver_bytes = HELPER_APP_VERSION.as_bytes();
        let ver_len = ver_bytes.len().min(64);
        let mut ack = Vec::with_capacity(2 + ver_len);
        ack.push(HANDSHAKE_ACK_OK);
        ack.push(ver_len as u8);
        ack.extend_from_slice(&ver_bytes[..ver_len]);

        while !is_stop_event_signaled(stop_event) {
            if !wait_connect_with_stop(&pipe, stop_event) {
                if is_stop_event_signaled(stop_event) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }

            let client_pid = verify_service_pipe_client(pipe.handle, session_id, &self_exe);
            let mut hs = [0u8; 5];
            let handshake_ok = client_pid.is_some()
                && pipe
                    .read_exact_timeout(&mut hs, HANDSHAKE_IO_TIMEOUT_MS)
                    .is_ok()
                && hs[0..4] == HANDSHAKE_MAGIC
                && hs[4] == SERVICE_HANDSHAKE_VERSION
                && pipe
                    .write_all_timeout(&ack, HANDSHAKE_IO_TIMEOUT_MS)
                    .is_ok();

            if handshake_ok && let Some(pid) = client_pid {
                serve_elevated_command_loop(&mut pipe, pid, stop_event);
            }

            // SAFETY: Disconnects client cleanly before accepting the next session reconnect.
            unsafe {
                DisconnectNamedPipe(pipe.handle);
            }
        }
        if let Some(handle) = capture_server_handle {
            let _ = handle.join();
        }
        if let Some(handle) = update_server_handle {
            let _ = handle.join();
        }
        0
    }

    // -------------------------------------------------------------------------
    // `LocalSystem` Session-N Secure Desktop (`WinSta0\Winlogon`) Capture Pipe
    // -------------------------------------------------------------------------

    const CAPTURE_PIPE_BUF_BYTES: u32 = 65_536;
    const CAPTURE_REQUEST_TIMEOUT_MS: u32 = 2_500;
    const CAPTURE_RESPONSE_TIMEOUT_MS: u32 = 3_000;

    /// Returns `true` when the active interactive input desktop cannot be opened by the current
    /// process (e.g. `WinSta0\Winlogon` Lock Screen / Login Screen / UAC Secure Desktop queried
    /// from Medium or High IL).
    pub fn is_active_input_desktop_inaccessible() -> bool {
        use windows::Win32::System::StationsAndDesktops::{
            CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, OpenInputDesktop,
        };

        // SAFETY: Read-only Win32 probe against the active interactive input desktop.
        match unsafe {
            OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(0x0001), // DESKTOP_READOBJECTS
            )
        } {
            Ok(h) => {
                // SAFETY: Releases transient desktop handle returned by `OpenInputDesktop`.
                let _ = unsafe { CloseDesktop(h) };
                false
            }
            Err(_) => true,
        }
    }

    fn enumerate_desktop_monitors_on_thread() -> Vec<CaptureMonitorRect> {
        unsafe extern "system" fn visit(
            _monitor: HMONITOR,
            _hdc: HDC,
            rect: *mut RECT,
            data: LPARAM,
        ) -> i32 {
            if rect.is_null() || data == 0 {
                return 1;
            }
            // SAFETY: `EnumDisplayMonitors` invokes `visit` synchronously with valid pointers.
            let (out, r) = unsafe { (&mut *(data as *mut Vec<CaptureMonitorRect>), &*rect) };
            let width = r.right.saturating_sub(r.left).max(0) as u32;
            let height = r.bottom.saturating_sub(r.top).max(0) as u32;
            if width > 0 && height > 0 {
                out.push(CaptureMonitorRect {
                    left: r.left,
                    top: r.top,
                    width,
                    height,
                });
            }
            1
        }

        let mut monitors: Vec<CaptureMonitorRect> = Vec::with_capacity(4);
        // SAFETY: `monitors` outlives the synchronous `EnumDisplayMonitors` callback.
        unsafe {
            let _ = EnumDisplayMonitors(
                ptr::null_mut(),
                ptr::null(),
                Some(visit),
                (&raw mut monitors) as LPARAM,
            );
        }
        if monitors.is_empty() {
            // SAFETY: Read-only display dimension fallback if monitor enumeration yields empty.
            let (left, top, width, height) = unsafe {
                let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
                let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
                if vw > 0 && vh > 0 {
                    (vx, vy, vw as u32, vh as u32)
                } else {
                    (
                        0,
                        0,
                        GetSystemMetrics(SM_CXSCREEN).max(1) as u32,
                        GetSystemMetrics(SM_CYSCREEN).max(1) as u32,
                    )
                }
            };
            monitors.push(CaptureMonitorRect {
                left,
                top,
                width,
                height,
            });
        }
        monitors
    }

    #[allow(clippy::too_many_lines)]
    fn capture_gdi_bgra_on_current_thread(
        display_index: u32,
        max_width: u32,
    ) -> Result<ElevatedCapturedFrame, String> {
        let monitors = enumerate_desktop_monitors_on_thread();
        let target = select_canonical_capture_monitor(&monitors, display_index)
            .ok_or_else(|| "no active display found on current Windows desktop".to_owned())?;
        let (dst_w, dst_h) = compute_capture_scaled_dims(target.width, target.height, max_width);

        // SAFETY: Standard Win32 GDI BitBlt/StretchBlt + GetDIBits capture on the calling
        // thread's currently bound desktop (`Default` or `Winlogon`) with deterministic cleanup.
        unsafe {
            let screen_dc = GetDC(ptr::null_mut());
            if screen_dc.is_null() {
                return Err(format!("GetDC(NULL) failed: {}", io::Error::last_os_error()));
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                let err = io::Error::last_os_error();
                ReleaseDC(ptr::null_mut(), screen_dc);
                return Err(format!("CreateCompatibleDC failed: {err}"));
            }
            let bmp = CreateCompatibleBitmap(screen_dc, dst_w as i32, dst_h as i32);
            if bmp.is_null() {
                let err = io::Error::last_os_error();
                DeleteDC(mem_dc);
                ReleaseDC(ptr::null_mut(), screen_dc);
                return Err(format!("CreateCompatibleBitmap failed: {err}"));
            }
            let old_obj = SelectObject(mem_dc, bmp);
            let blt_ok = if dst_w == target.width && dst_h == target.height {
                BitBlt(
                    mem_dc,
                    0,
                    0,
                    dst_w as i32,
                    dst_h as i32,
                    screen_dc,
                    target.left,
                    target.top,
                    SRCCOPY,
                )
            } else {
                let _ = SetStretchBltMode(mem_dc, HALFTONE);
                let _ = SetBrushOrgEx(mem_dc, 0, 0, ptr::null_mut());
                StretchBlt(
                    mem_dc,
                    0,
                    0,
                    dst_w as i32,
                    dst_h as i32,
                    screen_dc,
                    target.left,
                    target.top,
                    target.width as i32,
                    target.height as i32,
                    SRCCOPY,
                )
            };

            let mut bgra = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: dst_w as i32,
                biHeight: -(dst_h as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };

            let lines = if blt_ok != 0 {
                GetDIBits(
                    mem_dc,
                    bmp,
                    0,
                    dst_h,
                    bgra.as_mut_ptr().cast(),
                    &raw mut bmi,
                    DIB_RGB_COLORS,
                )
            } else {
                0
            };
            let os_err = if blt_ok == 0 || lines == 0 {
                Some(io::Error::last_os_error())
            } else {
                None
            };

            SelectObject(mem_dc, old_obj);
            DeleteObject(bmp);
            DeleteDC(mem_dc);
            ReleaseDC(ptr::null_mut(), screen_dc);

            if let Some(err) = os_err {
                return Err(format!(
                    "LocalSystem GDI capture failed (blt_ok={blt_ok} lines={lines}): {err}"
                ));
            }

            // Force opaque alpha so hybrid tile hashes and hardware encoders receive clean BGRA8.
            for px in bgra.as_chunks_mut::<4>().0 {
                px[3] = 0xFF;
            }
            Ok(ElevatedCapturedFrame {
                width: dst_w,
                height: dst_h,
                bgra,
            })
        }
    }

    enum CaptureDispatchOutcome {
        Done(Result<ElevatedCapturedFrame, String>),
        NeedRespawn,
    }

    struct CaptureDispatchReq {
        display_index: u32,
        max_width: u32,
        reply: mpsc::SyncSender<CaptureDispatchOutcome>,
    }

    struct DesktopCaptureWorker {
        bound_desktop: String,
        tx: Option<mpsc::SyncSender<CaptureDispatchReq>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl DesktopCaptureWorker {
        fn spawn() -> Option<Self> {
            let (req_tx, req_rx) = mpsc::sync_channel::<CaptureDispatchReq>(2);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<String, String>>(1);
            let handle = std::thread::Builder::new()
                .name("unbezel-desktop-capture".to_owned())
                .spawn(move || {
                    let mut bound_desktop = match bind_thread_to_active_input_desktop() {
                        Ok(name) => {
                            let _ = ready_tx.send(Ok(name.clone()));
                            name
                        }
                        Err(err) => {
                            let msg = format!("initial capture desktop bind failed: {err}");
                            append_service_diag_log("capture", &msg);
                            let _ = ready_tx.send(Err(msg));
                            String::new()
                        }
                    };

                    while let Ok(req) = req_rx.recv() {
                        match capture_gdi_bgra_on_current_thread(req.display_index, req.max_width) {
                            Ok(frame) => {
                                let _ = req.reply.send(CaptureDispatchOutcome::Done(Ok(frame)));
                            }
                            Err(first_err) => match bind_thread_to_active_input_desktop() {
                                Ok(new_desk) => {
                                    if !new_desk.eq_ignore_ascii_case(&bound_desktop) {
                                        append_service_diag_log(
                                            "capture",
                                            &format!(
                                                "rebound capture desktop inline: {bound_desktop} -> {new_desk}"
                                            ),
                                        );
                                        bound_desktop = new_desk;
                                    }
                                    let retry = capture_gdi_bgra_on_current_thread(
                                        req.display_index,
                                        req.max_width,
                                    );
                                    let _ = req.reply.send(CaptureDispatchOutcome::Done(retry));
                                }
                                Err(bind_err) => {
                                    append_service_diag_log(
                                        "capture",
                                        &format!(
                                            "capture desktop rebind requires fresh thread (desktop={bound_desktop} cap_err={first_err} bind_err={bind_err})"
                                        ),
                                    );
                                    let _ = req.reply.send(CaptureDispatchOutcome::NeedRespawn);
                                    return;
                                }
                            },
                        }
                    }
                })
                .ok()?;

            let bound_desktop = match ready_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(name)) => name,
                _ => String::new(),
            };
            Some(Self {
                bound_desktop,
                tx: Some(req_tx),
                handle: Some(handle),
            })
        }

        fn capture(&self, display_index: u32, max_width: u32) -> Option<CaptureDispatchOutcome> {
            let tx = self.tx.as_ref()?;
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            tx.send(CaptureDispatchReq {
                display_index,
                max_width,
                reply: reply_tx,
            })
            .ok()?;
            reply_rx.recv_timeout(Duration::from_secs(2)).ok()
        }

        fn stop(mut self) {
            self.tx.take();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    impl Drop for DesktopCaptureWorker {
        fn drop(&mut self) {
            self.tx.take();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    struct DesktopCaptureDispatcher {
        worker: Option<DesktopCaptureWorker>,
        last_desktop_check: Instant,
    }

    impl DesktopCaptureDispatcher {
        fn new() -> Self {
            Self {
                worker: DesktopCaptureWorker::spawn(),
                last_desktop_check: Instant::now(),
            }
        }

        fn respawn_worker(&mut self) {
            if let Some(old) = self.worker.take() {
                old.stop();
            }
            self.worker = DesktopCaptureWorker::spawn();
            self.last_desktop_check = Instant::now();
        }

        fn maybe_refresh_desktop(&mut self) {
            if self.last_desktop_check.elapsed() < Duration::from_millis(100) {
                return;
            }
            self.last_desktop_check = Instant::now();
            if let Some(active_name) = query_active_input_desktop_name()
                && let Some(ref w) = self.worker
                && needs_input_desktop_rebind(&w.bound_desktop, &active_name)
            {
                append_service_diag_log(
                    "capture",
                    &format!(
                        "active capture desktop switched ({} -> {active_name}); respawning clean capture thread",
                        if w.bound_desktop.is_empty() {
                            "<unbound>"
                        } else {
                            &w.bound_desktop
                        }
                    ),
                );
                self.respawn_worker();
            }
        }

        fn capture(
            &mut self,
            display_index: u32,
            max_width: u32,
        ) -> Result<ElevatedCapturedFrame, String> {
            self.maybe_refresh_desktop();
            if self.worker.is_none() {
                self.respawn_worker();
            }
            if let Some(ref w) = self.worker {
                match w.capture(display_index, max_width) {
                    Some(CaptureDispatchOutcome::Done(res)) => return res,
                    Some(CaptureDispatchOutcome::NeedRespawn) | None => {}
                }
            }
            self.respawn_worker();
            if let Some(ref w) = self.worker
                && let Some(CaptureDispatchOutcome::Done(res)) =
                    w.capture(display_index, max_width)
            {
                return res;
            }
            Err("LocalSystem desktop capture worker failed to capture active desktop".to_owned())
        }

        fn shutdown(&mut self) {
            if let Some(old) = self.worker.take() {
                old.stop();
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn serve_elevated_capture_loop(
        pipe: &mut OverlappedPipe,
        client_pid: u32,
        external_stop_event: Option<HANDLE>,
    ) {
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let server_pipe_cancel = Arc::new(Mutex::new(pipe.raw_handle_isize()));
        // SAFETY: Creates unnamed manual-reset completion event for capture watchdog teardown.
        let conn_done_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        let conn_done_raw = conn_done_event as isize;
        let ext_stop_raw = external_stop_event.map_or(0isize, |h| h as isize);

        let watchdog = {
            let flag = Arc::clone(&shutdown_requested);
            let cancel_slot = Arc::clone(&server_pipe_cancel);
            std::thread::Builder::new()
                .name("unbezel-capture-watchdog".to_owned())
                .spawn(move || {
                    // SAFETY: Cancels server capture pipe I/O immediately on client exit or stop.
                    unsafe {
                        let proc = OpenProcess(PROCESS_SYNCHRONIZE, 0, client_pid);
                        let mut handles: [HANDLE; 3] = [ptr::null_mut(); 3];
                        let mut count = 0u32;
                        let done_idx = if conn_done_raw != 0 {
                            let idx = count;
                            handles[count as usize] = conn_done_raw as HANDLE;
                            count += 1;
                            Some(idx)
                        } else {
                            None
                        };
                        if !proc.is_null() {
                            handles[count as usize] = proc;
                            count += 1;
                        }
                        if ext_stop_raw != 0 {
                            handles[count as usize] = ext_stop_raw as HANDLE;
                            count += 1;
                        }
                        let mut triggered_cancel = false;
                        if count > 0 {
                            let wait =
                                WaitForMultipleObjects(count, handles.as_ptr(), 0, u32::MAX);
                            let signalled_idx = wait.wrapping_sub(WAIT_OBJECT_0);
                            if done_idx != Some(signalled_idx) {
                                triggered_cancel = true;
                            }
                        }
                        if !proc.is_null() {
                            CloseHandle(proc);
                        }
                        if triggered_cancel {
                            flag.store(true, Ordering::Release);
                            let guard = cancel_slot
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if *guard != 0 {
                                CancelIoEx(*guard as HANDLE, ptr::null());
                            }
                        }
                    }
                })
                .ok()
        };

        let mut dispatcher = DesktopCaptureDispatcher::new();
        let mut resp_wire = Vec::new();

        loop {
            if shutdown_requested.load(Ordering::Acquire) {
                break;
            }
            let req = {
                let mut reader = TimeoutReader {
                    pipe,
                    timeout_ms: u32::MAX,
                };
                match read_capture_request(&mut reader) {
                    Ok(r) => r,
                    Err(_) => break,
                }
            };
            match req {
                ElevatedCaptureRequest::Shutdown => break,
                ElevatedCaptureRequest::CaptureDisplay {
                    display_index,
                    max_width,
                } => {
                    let result = dispatcher.capture(display_index, max_width);
                    if encode_capture_response(&result, &mut resp_wire).is_err() {
                        let fallback_err: Result<ElevatedCapturedFrame, String> =
                            Err("failed to encode captured desktop frame".to_owned());
                        let _ = encode_capture_response(&fallback_err, &mut resp_wire);
                    }
                    if pipe
                        .write_all_timeout(&resp_wire, CAPTURE_RESPONSE_TIMEOUT_MS)
                        .is_err()
                    {
                        break;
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
        if !conn_done_event.is_null() {
            // SAFETY: Signals watchdog thread to exit cleanly before handle close.
            unsafe {
                SetEvent(conn_done_event);
            }
        }
        if let Some(handle) = watchdog {
            let _ = handle.join();
        }
        if !conn_done_event.is_null() {
            // SAFETY: Watchdog thread has joined; safe to close event handle.
            unsafe {
                CloseHandle(conn_done_event);
            }
        }
        dispatcher.shutdown();
    }

    #[allow(clippy::too_many_lines)]
    fn run_elevated_capture_server(session_id: u32, self_exe: &Path, stop_event_raw: isize) {
        let stop_event = (stop_event_raw != 0).then_some(stop_event_raw as HANDLE);
        let pipe_name = service_capture_pipe_name_for_session(session_id);
        let pipe_w = to_wide_nul(&pipe_name);
        let sddl_w = to_wide_nul(service_pipe_sddl());

        let mut raw_pipe: HANDLE = INVALID_HANDLE_VALUE;
        for _ in 0..20 {
            if is_stop_event_signaled(stop_event) {
                return;
            }
            // SAFETY: Creates session-scoped SDDL-restricted overlapped Named Pipe for capture.
            let h = unsafe {
                let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &raw mut sd,
                    ptr::null_mut(),
                ) == 0
                    || sd.is_null()
                {
                    append_service_diag_log(
                        "capture",
                        "ConvertStringSecurityDescriptorToSecurityDescriptorW failed for capture pipe",
                    );
                    return;
                }
                let sa = SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd,
                    bInheritHandle: 0,
                };
                let created = CreateNamedPipeW(
                    pipe_w.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    CAPTURE_PIPE_BUF_BYTES,
                    CAPTURE_PIPE_BUF_BYTES,
                    0,
                    &raw const sa,
                );
                LocalFree(sd);
                created
            };
            if h != INVALID_HANDLE_VALUE && !h.is_null() {
                raw_pipe = h;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if raw_pipe == INVALID_HANDLE_VALUE || raw_pipe.is_null() {
            append_service_diag_log(
                "capture",
                &format!("failed to create capture pipe {pipe_name}"),
            );
            return;
        }

        let Ok(mut pipe) = OverlappedPipe::new(raw_pipe) else {
            return;
        };

        let ver_bytes = HELPER_APP_VERSION.as_bytes();
        let ver_len = ver_bytes.len().min(64);
        let mut ack = Vec::with_capacity(2 + ver_len);
        ack.push(HANDSHAKE_ACK_OK);
        ack.push(ver_len as u8);
        ack.extend_from_slice(&ver_bytes[..ver_len]);

        while !is_stop_event_signaled(stop_event) {
            if !wait_connect_with_stop(&pipe, stop_event) {
                if is_stop_event_signaled(stop_event) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }

            let client_pid = verify_service_pipe_client(pipe.handle, session_id, self_exe);
            let mut hs = [0u8; 5];
            let handshake_ok = client_pid.is_some()
                && pipe
                    .read_exact_timeout(&mut hs, HANDSHAKE_IO_TIMEOUT_MS)
                    .is_ok()
                && hs[0..4] == CAPTURE_HANDSHAKE_MAGIC
                && hs[4] == SERVICE_CAPTURE_HANDSHAKE_VERSION
                && pipe
                    .write_all_timeout(&ack, HANDSHAKE_IO_TIMEOUT_MS)
                    .is_ok();

            if handshake_ok && let Some(pid) = client_pid {
                serve_elevated_capture_loop(&mut pipe, pid, stop_event);
            }

            // SAFETY: Clean disconnect before accepting the next capture session.
            unsafe {
                DisconnectNamedPipe(pipe.handle);
            }
        }
    }

    /// Persistent mutually-authenticated client to the `LocalSystem` Session-N Secure Desktop
    /// capture pipe (`\\.\pipe\unbezel-capture-service-s{sid}`).
    pub struct ElevatedCaptureClient {
        pipe: OverlappedPipe,
        req_wire: Vec<u8>,
    }

    impl std::fmt::Debug for ElevatedCaptureClient {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ElevatedCaptureClient").finish_non_exhaustive()
        }
    }

    impl ElevatedCaptureClient {
        /// Connects to the running `LocalSystem` Session-N capture pipe, verifying SYSTEM owner,
        /// canonical executable path, and matching application version.
        #[allow(clippy::too_many_lines)]
        pub fn connect_service(wait_timeout: Duration) -> Result<Self, ConnectElevatedError> {
            let session_id = current_process_session_id().ok_or_else(|| {
                ConnectElevatedError::Other("无法查询当前 Windows 交互会话 ID".to_owned())
            })?;
            let current_exe = std::env::current_exe().map_err(|e| {
                ConnectElevatedError::Other(format!("resolve current_exe failed: {e}"))
            })?;
            let protected_exe = protected_helper_exe_path();
            let pipe_name = service_capture_pipe_name_for_session(session_id);
            let pipe_w = to_wide_nul(&pipe_name);
            let deadline = Instant::now() + wait_timeout;
            let mut handle: HANDLE = INVALID_HANDLE_VALUE;
            let mut last_open_err: Option<io::Error> = None;

            loop {
                // SAFETY: Opens our session-scoped overlapped Secure Desktop capture Named Pipe.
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
                if Instant::now() >= deadline {
                    break;
                }
                // SAFETY: Brief bounded wait for capture pipe availability.
                unsafe {
                    WaitNamedPipeW(pipe_w.as_ptr(), 40);
                }
                std::thread::sleep(Duration::from_millis(25));
            }

            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                let detail = last_open_err.map_or_else(|| "unknown".to_owned(), |e| e.to_string());
                return Err(ConnectElevatedError::Other(format!(
                    "无法连接系统安全桌面采集服务（{detail}）"
                )));
            }

            let mut server_pid = 0u32;
            // SAFETY: Queries server PID on connected Named Pipe handle.
            let pid_ok = unsafe { GetNamedPipeServerProcessId(handle, &raw mut server_pid) != 0 };
            let pipe_is_system = is_handle_owned_by_system(handle);
            let path_matches = query_process_image_path(server_pid).map(|p| {
                same_executable_path(&p, &current_exe)
                    || same_executable_path(&p, &protected_exe)
            });
            let server_verified = pid_ok && pipe_is_system && path_matches.unwrap_or(true);
            if !server_verified {
                // SAFETY: Close unverified pipe handle immediately.
                unsafe {
                    CloseHandle(handle);
                }
                return Err(ConnectElevatedError::Other(
                    "系统安全桌面采集服务身份校验失败（已拒绝连接）".to_owned(),
                ));
            }

            let mut pipe = OverlappedPipe::new(handle).map_err(|e| {
                ConnectElevatedError::Other(format!("初始化安全桌面采集管道事件失败: {e}"))
            })?;
            let mut hs = [0u8; 5];
            hs[0..4].copy_from_slice(&CAPTURE_HANDSHAKE_MAGIC);
            hs[4] = SERVICE_CAPTURE_HANDSHAKE_VERSION;
            if let Err(e) = pipe.write_all_timeout(&hs, HANDSHAKE_IO_TIMEOUT_MS) {
                return Err(ConnectElevatedError::Other(format!(
                    "发送安全桌面采集握手失败: {e}"
                )));
            }
            let mut ack_hdr = [0u8; 2];
            if let Err(e) = pipe.read_exact_timeout(&mut ack_hdr, HANDSHAKE_IO_TIMEOUT_MS) {
                return Err(ConnectElevatedError::Outdated(format!(
                    "系统服务协议不兼容或版本已过期（{e}），请在「系统权限」点击「更新服务」"
                )));
            }
            if ack_hdr[0] != HANDSHAKE_ACK_OK {
                return Err(ConnectElevatedError::Other(
                    "系统安全桌面采集服务拒绝握手认证".to_owned(),
                ));
            }
            let ver_len = usize::from(ack_hdr[1]);
            if ver_len == 0 || ver_len > 64 {
                return Err(ConnectElevatedError::Outdated(
                    "系统服务版本信息异常，请在「系统权限」点击「更新服务」".to_owned(),
                ));
            }
            let mut ver_buf = vec![0u8; ver_len];
            if let Err(e) = pipe.read_exact_timeout(&mut ver_buf, HANDSHAKE_IO_TIMEOUT_MS) {
                return Err(ConnectElevatedError::Other(format!(
                    "读取系统服务版本信息失败: {e}"
                )));
            }
            let server_version = String::from_utf8_lossy(&ver_buf);
            if server_version != HELPER_APP_VERSION {
                return Err(ConnectElevatedError::Outdated(format!(
                    "系统服务版本已过期（服务 v{server_version}，当前应用 v{HELPER_APP_VERSION}），请在「系统权限」点击「更新服务」"
                )));
            }

            Ok(Self {
                pipe,
                req_wire: Vec::with_capacity(16),
            })
        }

        /// Requests a fresh opaque BGRA8 capture of canonical display `display_index` from the
        /// `LocalSystem` Session-N agent bound to the active input desktop (`Winlogon` or `Default`).
        pub fn capture_display(
            &mut self,
            display_index: u32,
            max_width: u32,
        ) -> Result<ElevatedCapturedFrame, String> {
            encode_capture_request(
                ElevatedCaptureRequest::CaptureDisplay {
                    display_index,
                    max_width,
                },
                &mut self.req_wire,
            );
            self.pipe
                .write_all_timeout(&self.req_wire, CAPTURE_REQUEST_TIMEOUT_MS)
                .map_err(|e| format!("write elevated capture request failed: {e}"))?;
            let mut reader = TimeoutReader {
                pipe: &mut self.pipe,
                timeout_ms: CAPTURE_RESPONSE_TIMEOUT_MS,
            };
            read_capture_response(&mut reader)
                .map_err(|e| format!("read elevated capture response failed: {e}"))?
        }
    }

    impl Drop for ElevatedCaptureClient {
        fn drop(&mut self) {
            encode_capture_request(ElevatedCaptureRequest::Shutdown, &mut self.req_wire);
            let _ = self.pipe.write_all_timeout(&self.req_wire, 50);
        }
    }

    // -------------------------------------------------------------------------
    // `LocalSystem` Session-N Signed Zero-UAC Self-Update Pipe
    // -------------------------------------------------------------------------

    const UPDATE_PIPE_IO_TIMEOUT_MS: u32 = 15_000;

    fn resolve_trusted_target_exe_for_update(self_exe: &Path) -> Result<PathBuf, String> {
        let protected_exe = protected_helper_exe_path();
        if same_executable_path(self_exe, &protected_exe) {
            let rec = read_protected_install_record().ok_or_else(|| {
                "无法读取受保护的安装记录 client-install.json，拒绝静默更新".to_owned()
            })?;
            let target = PathBuf::from(rec.client_exe_path.trim());
            if target.as_os_str().is_empty()
                || !target
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
                || is_path_strictly_inside(&target, &protected_update_staging_root())
            {
                return Err("安装记录中的目标程序路径非法，拒绝静默更新".to_owned());
            }
            Ok(target)
        } else if is_admin_protected_install_path(
            &normalize_win_path(self_exe),
            &system_drive_prefix(),
        ) {
            Ok(self_exe.to_path_buf())
        } else {
            Err("系统服务二进制位于非受信任路径，拒绝静默更新".to_owned())
        }
    }

    fn copy_file_to_protected_staging(
        src: &Path,
        dst: &Path,
        max_bytes: u64,
    ) -> Result<(), String> {
        let _src_guard = open_no_reparse_handle(src, READ_CONTROL, false)?;
        let meta = std::fs::metadata(src)
            .map_err(|e| format!("读取待验证更新文件信息失败: {e}"))?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > max_bytes {
            return Err(format!(
                "待验证更新文件体积非法 ({} bytes, 上限 {max_bytes})",
                meta.len()
            ));
        }
        let src_file = std::fs::File::open(src)
            .map_err(|e| format!("打开待验证更新文件失败: {e}"))?;
        let mut bounded = src_file.take(max_bytes.saturating_add(1));
        let mut dst_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .access_mode(GENERIC_WRITE | READ_CONTROL | WRITE_DAC | WRITE_OWNER)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(dst)
            .map_err(|e| format!("创建受保护暂存文件失败: {e}"))?;
        let copied = io::copy(&mut bounded, &mut dst_file);
        match copied {
            Ok(n) if n > 0 && n <= max_bytes => {}
            Ok(n) => {
                drop(dst_file);
                let _ = std::fs::remove_file(dst);
                return Err(format!("更新文件体积超过安全上限 ({n} bytes)"));
            }
            Err(e) => {
                drop(dst_file);
                let _ = std::fs::remove_file(dst);
                return Err(format!("复制更新文件至受保护目录失败: {e}"));
            }
        }
        if let Err(e) = dst_file.sync_all() {
            drop(dst_file);
            let _ = std::fs::remove_file(dst);
            return Err(format!("刷新受保护暂存文件失败: {e}"));
        }
        let sec = apply_protected_security_to_handle(dst_file.as_raw_handle() as HANDLE);
        drop(dst_file);
        if let Err(e) = sec {
            let _ = std::fs::remove_file(dst);
            return Err(e);
        }
        Ok(())
    }

    /// Re-verifies that `--apply-signed-service-update` is executing elevated from inside the
    /// Admin+SYSTEM-only staging directory, that `job_path` and its `payload_path` live inside the
    /// same protected staging folder (non-reparse, Admin/SYSTEM owned), and that `target_exe_path`
    /// matches the trusted installed application path.
    pub fn verify_protected_update_job(job_path: &Path) -> Result<ProtectedUpdateJob, String> {
        if !is_process_elevated() {
            return Err("静默更新进程缺少管理员/SYSTEM 权限".to_owned());
        }
        let current_exe = std::env::current_exe()
            .map_err(|e| format!("解析静默更新进程路径失败: {e}"))?;
        let staging_root = protected_update_staging_root();
        if !is_path_strictly_inside(&current_exe, &staging_root) {
            return Err("静默更新进程未运行于受保护暂存目录内，已拒绝执行".to_owned());
        }
        let Some(run_dir) = current_exe.parent() else {
            return Err("无法解析静默更新暂存目录".to_owned());
        };
        if !is_path_strictly_inside(job_path, run_dir) {
            return Err("更新任务文件不在受保护暂存目录内，已拒绝执行".to_owned());
        }
        let job_handle = open_no_reparse_handle(job_path, READ_CONTROL, false)?;
        if !is_file_handle_owned_by_admin_or_system(job_handle.0) {
            return Err("更新任务文件属主非 Administrators/SYSTEM，已拒绝执行".to_owned());
        }
        drop(job_handle);

        let raw = std::fs::read_to_string(job_path)
            .map_err(|e| format!("读取受保护更新任务失败: {e}"))?;
        let job: ProtectedUpdateJob = serde_json::from_str(&raw)
            .map_err(|e| format!("解析受保护更新任务失败: {e}"))?;
        let payload = Path::new(&job.payload_path);
        if !is_path_strictly_inside(payload, run_dir) {
            return Err("更新包不在受保护暂存目录内，已拒绝执行".to_owned());
        }
        let payload_handle = open_no_reparse_handle(payload, READ_CONTROL, false)?;
        if !is_file_handle_owned_by_admin_or_system(payload_handle.0) {
            return Err("更新包属主非 Administrators/SYSTEM，已拒绝执行".to_owned());
        }
        drop(payload_handle);

        let target = Path::new(&job.target_exe_path);
        let sys_drive = system_drive_prefix();
        let target_trusted = is_admin_protected_install_path(&job.target_exe_path, &sys_drive)
            || read_protected_install_record()
                .is_some_and(|rec| same_executable_path(target, Path::new(&rec.client_exe_path)));
        if !target_trusted || is_path_strictly_inside(target, &staging_root) {
            return Err("更新目标路径未通过受保护安装记录校验，已拒绝执行".to_owned());
        }
        Ok(job)
    }

    #[allow(clippy::too_many_lines)]
    fn handle_elevated_update_request(
        req: &ElevatedUpdateRequest,
        client_pid: u32,
        session_id: u32,
        self_exe: &Path,
    ) -> Result<(), String> {
        validate_elevated_update_request(req)?;
        let target_exe = resolve_trusted_target_exe_for_update(self_exe)?;

        let prog_data = program_data_dir();
        let _pd_handle = open_no_reparse_handle(&prog_data, READ_CONTROL, true)?;
        ensure_secure_admin_dir(&prog_data.join("Unbezel"))?;
        ensure_secure_admin_dir(&protected_helper_dir())?;
        let staging_root = protected_update_staging_root();
        ensure_secure_admin_dir(&staging_root)?;

        let rand = hex_encode(&random_bytes::<8>()?);
        let run_dir = staging_root.join(format!("run-{}-{rand}", now_epoch_ms()));
        ensure_secure_admin_dir(&run_dir)?;

        let payload_path = run_dir.join(format!("payload.{}", req.archive_ext));
        let applier_path = run_dir.join("unbezel-applier.exe");
        let job_path = run_dir.join("job.json");

        if let Err(e) = copy_file_to_protected_staging(
            Path::new(&req.archive_path),
            &payload_path,
            MAX_ELEVATED_UPDATE_ARCHIVE_BYTES,
        ) {
            let _ = std::fs::remove_dir_all(&run_dir);
            return Err(e);
        }
        if let Err(e) = copy_file_to_protected_staging(
            self_exe,
            &applier_path,
            MAX_ELEVATED_UPDATE_ARCHIVE_BYTES,
        ) {
            let _ = std::fs::remove_dir_all(&run_dir);
            return Err(e);
        }

        let job = ProtectedUpdateJob {
            payload_path: normalize_win_path(&payload_path),
            archive_ext: req.archive_ext.clone(),
            target_exe_path: normalize_win_path(&target_exe),
            version: req.version.trim().to_owned(),
            platform_key: req.platform_key.clone(),
            signature_b64: req.signature_b64.trim().to_owned(),
            client_pid,
            session_id,
        };
        let job_bytes = serde_json::to_vec(&job)
            .map_err(|e| format!("序列化更新任务失败: {e}"))?;
        if let Err(e) = write_protected_file_bytes(&run_dir, &job_path, &job_bytes) {
            let _ = std::fs::remove_dir_all(&run_dir);
            return Err(e);
        }

        // Spawn the detached `LocalSystem` applier which re-verifies the compiled-in Ed25519
        // signature & semver monotonicity on the protected staging copy before applying anything.
        let spawn_res = Command::new(&applier_path)
            .args([
                "--apply-signed-service-update",
                "--job",
                &job_path.to_string_lossy(),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if let Err(e) = spawn_res {
            let _ = std::fs::remove_dir_all(&run_dir);
            return Err(format!("启动系统服务静默更新进程失败: {e}"));
        }
        append_service_diag_log(
            "update",
            &format!(
                "spawned LocalSystem signed update applier version={} client_pid={} session={}",
                job.version, client_pid, session_id
            ),
        );
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn run_elevated_update_server(session_id: u32, self_exe: &Path, stop_event_raw: isize) {
        let stop_event = (stop_event_raw != 0).then_some(stop_event_raw as HANDLE);
        let pipe_name = service_update_pipe_name_for_session(session_id);
        let pipe_w = to_wide_nul(&pipe_name);
        let sddl_w = to_wide_nul(service_pipe_sddl());

        let mut raw_pipe: HANDLE = INVALID_HANDLE_VALUE;
        for _ in 0..20 {
            if is_stop_event_signaled(stop_event) {
                return;
            }
            // SAFETY: Creates session-scoped SDDL-restricted overlapped Named Pipe for signed updates.
            let h = unsafe {
                let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &raw mut sd,
                    ptr::null_mut(),
                ) == 0
                    || sd.is_null()
                {
                    append_service_diag_log(
                        "update",
                        "ConvertStringSecurityDescriptorToSecurityDescriptorW failed for update pipe",
                    );
                    return;
                }
                let sa = SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd,
                    bInheritHandle: 0,
                };
                let created = CreateNamedPipeW(
                    pipe_w.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    16_384,
                    16_384,
                    0,
                    &raw const sa,
                );
                LocalFree(sd);
                created
            };
            if h != INVALID_HANDLE_VALUE && !h.is_null() {
                raw_pipe = h;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if raw_pipe == INVALID_HANDLE_VALUE || raw_pipe.is_null() {
            append_service_diag_log("update", &format!("failed to create update pipe {pipe_name}"));
            return;
        }

        let Ok(mut pipe) = OverlappedPipe::new(raw_pipe) else {
            return;
        };

        let ver_bytes = HELPER_APP_VERSION.as_bytes();
        let ver_len = ver_bytes.len().min(64);
        let mut ack = Vec::with_capacity(2 + ver_len);
        ack.push(HANDSHAKE_ACK_OK);
        ack.push(ver_len as u8);
        ack.extend_from_slice(&ver_bytes[..ver_len]);

        let mut resp_wire = Vec::new();
        while !is_stop_event_signaled(stop_event) {
            if !wait_connect_with_stop(&pipe, stop_event) {
                if is_stop_event_signaled(stop_event) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }

            let client_pid = verify_service_pipe_client(pipe.handle, session_id, self_exe);
            let mut hs = [0u8; 5];
            let handshake_ok = client_pid.is_some()
                && pipe
                    .read_exact_timeout(&mut hs, HANDSHAKE_IO_TIMEOUT_MS)
                    .is_ok()
                && hs[0..4] == UPDATE_HANDSHAKE_MAGIC
                && hs[4] == SERVICE_UPDATE_HANDSHAKE_VERSION
                && pipe
                    .write_all_timeout(&ack, HANDSHAKE_IO_TIMEOUT_MS)
                    .is_ok();

            if handshake_ok && let Some(pid) = client_pid {
                let req_res = {
                    let mut reader = TimeoutReader {
                        pipe: &mut pipe,
                        timeout_ms: UPDATE_PIPE_IO_TIMEOUT_MS,
                    };
                    read_update_request(&mut reader)
                };
                let outcome = match req_res {
                    Ok(req) => handle_elevated_update_request(&req, pid, session_id, self_exe),
                    Err(e) => Err(format!("读取静默更新请求失败: {e}")),
                };
                encode_update_response(&outcome, &mut resp_wire);
                let _ = pipe.write_all_timeout(&resp_wire, UPDATE_PIPE_IO_TIMEOUT_MS);
            }

            // SAFETY: Clean disconnect before accepting any future update request.
            unsafe {
                DisconnectNamedPipe(pipe.handle);
            }
        }
    }

    /// Requests the running `LocalSystem` Session-N agent to stage and execute an Ed25519-signed
    /// silent update with zero UAC prompts.
    #[allow(clippy::too_many_lines)]
    pub fn request_signed_service_update(
        req: &ElevatedUpdateRequest,
        wait_timeout: Duration,
    ) -> Result<(), ConnectElevatedError> {
        validate_elevated_update_request(req).map_err(ConnectElevatedError::Other)?;
        let session_id = current_process_session_id().ok_or_else(|| {
            ConnectElevatedError::Other("无法查询当前 Windows 交互会话 ID".to_owned())
        })?;
        let current_exe = std::env::current_exe().map_err(|e| {
            ConnectElevatedError::Other(format!("resolve current_exe failed: {e}"))
        })?;
        let protected_exe = protected_helper_exe_path();
        let pipe_name = service_update_pipe_name_for_session(session_id);
        let pipe_w = to_wide_nul(&pipe_name);
        let deadline = Instant::now() + wait_timeout;
        let mut handle: HANDLE = INVALID_HANDLE_VALUE;
        let mut last_open_err: Option<io::Error> = None;

        loop {
            // SAFETY: Opens our session-scoped overlapped signed-update Named Pipe.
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
            if Instant::now() >= deadline {
                break;
            }
            // SAFETY: Brief bounded wait for update pipe availability.
            unsafe {
                WaitNamedPipeW(pipe_w.as_ptr(), 40);
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            let detail = last_open_err.map_or_else(|| "unknown".to_owned(), |e| e.to_string());
            return Err(ConnectElevatedError::Other(format!(
                "无法连接系统服务静默更新管道（{detail}）"
            )));
        }

        let mut server_pid = 0u32;
        // SAFETY: Queries server PID on connected Named Pipe handle.
        let pid_ok = unsafe { GetNamedPipeServerProcessId(handle, &raw mut server_pid) != 0 };
        let pipe_is_system = is_handle_owned_by_system(handle);
        let path_matches = query_process_image_path(server_pid).map(|p| {
            same_executable_path(&p, &current_exe) || same_executable_path(&p, &protected_exe)
        });
        let server_verified = pid_ok && pipe_is_system && path_matches.unwrap_or(true);
        if !server_verified {
            // SAFETY: Close unverified pipe handle immediately.
            unsafe {
                CloseHandle(handle);
            }
            return Err(ConnectElevatedError::Other(
                "系统服务静默更新管道身份校验失败（已拒绝连接）".to_owned(),
            ));
        }

        let mut pipe = OverlappedPipe::new(handle).map_err(|e| {
            ConnectElevatedError::Other(format!("初始化静默更新管道事件失败: {e}"))
        })?;
        let mut hs = [0u8; 5];
        hs[0..4].copy_from_slice(&UPDATE_HANDSHAKE_MAGIC);
        hs[4] = SERVICE_UPDATE_HANDSHAKE_VERSION;
        if let Err(e) = pipe.write_all_timeout(&hs, HANDSHAKE_IO_TIMEOUT_MS) {
            return Err(ConnectElevatedError::Other(format!(
                "发送静默更新握手失败: {e}"
            )));
        }
        let mut ack_hdr = [0u8; 2];
        if let Err(e) = pipe.read_exact_timeout(&mut ack_hdr, HANDSHAKE_IO_TIMEOUT_MS) {
            return Err(ConnectElevatedError::Outdated(format!(
                "系统服务暂不支持静默更新协议（{e}）"
            )));
        }
        if ack_hdr[0] != HANDSHAKE_ACK_OK {
            return Err(ConnectElevatedError::Other(
                "系统服务拒绝静默更新握手认证".to_owned(),
            ));
        }
        let ver_len = usize::from(ack_hdr[1]);
        if ver_len == 0 || ver_len > 64 {
            return Err(ConnectElevatedError::Outdated(
                "系统服务版本信息异常".to_owned(),
            ));
        }
        let mut ver_buf = vec![0u8; ver_len];
        if let Err(e) = pipe.read_exact_timeout(&mut ver_buf, HANDSHAKE_IO_TIMEOUT_MS) {
            return Err(ConnectElevatedError::Other(format!(
                "读取系统服务版本信息失败: {e}"
            )));
        }
        let server_version = String::from_utf8_lossy(&ver_buf);
        if server_version != HELPER_APP_VERSION {
            return Err(ConnectElevatedError::Outdated(format!(
                "系统服务版本已过期（服务 v{server_version}，当前应用 v{HELPER_APP_VERSION}）"
            )));
        }

        let mut wire = Vec::new();
        encode_update_request(req, &mut wire).map_err(ConnectElevatedError::Other)?;
        pipe.write_all_timeout(&wire, UPDATE_PIPE_IO_TIMEOUT_MS)
            .map_err(|e| ConnectElevatedError::Other(format!("发送静默更新请求失败: {e}")))?;

        let mut reader = TimeoutReader {
            pipe: &mut pipe,
            timeout_ms: UPDATE_PIPE_IO_TIMEOUT_MS,
        };
        let resp = read_update_response(&mut reader)
            .map_err(|e| ConnectElevatedError::Other(format!("读取静默更新响应失败: {e}")))?;
        resp.map_err(ConnectElevatedError::Other)
    }

    // -------------------------------------------------------------------------
    // Session-0 `LocalSystem` Windows Service (`UnbezelInputService`)
    // -------------------------------------------------------------------------

    static SVC_STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);
    static SVC_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
    static SVC_WAKE_EVENT: AtomicIsize = AtomicIsize::new(0);

    fn signal_service_wakeup() {
        let raw = SVC_WAKE_EVENT.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Signals the service supervisor's manual/auto-reset wake event.
            unsafe {
                SetEvent(raw as HANDLE);
            }
        }
    }

    fn report_scm_status(state: u32, controls_accepted: u32, wait_hint_ms: u32) {
        let raw = SVC_STATUS_HANDLE.load(Ordering::Acquire);
        if raw == 0 {
            return;
        }
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: controls_accepted,
            dwWin32ExitCode: NO_ERROR,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: wait_hint_ms,
        };
        // SAFETY: Reports valid `SERVICE_STATUS` to SCM using registered status handle.
        unsafe {
            SetServiceStatus(raw as SERVICE_STATUS_HANDLE, &raw const status);
        }
    }

    unsafe extern "system" fn unbezel_service_ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut std::ffi::c_void,
        _context: *mut std::ffi::c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                SVC_STOP_REQUESTED.store(true, Ordering::Release);
                report_scm_status(SERVICE_STOP_PENDING, 0, 3_000);
                signal_service_wakeup();
            }
            SERVICE_CONTROL_SESSIONCHANGE | SERVICE_CONTROL_POWEREVENT => {
                signal_service_wakeup();
            }
            SERVICE_CONTROL_INTERROGATE => return NO_ERROR,
            _ => {}
        }
        NO_ERROR
    }

    fn create_service_stop_event(session_id: u32) -> Option<ScopedHandle> {
        let name_w = to_wide_nul(&service_agent_stop_event_name(session_id));
        let sddl_w = to_wide_nul(service_stop_event_sddl());
        // SAFETY: Creates a manual-reset named event restricted to SYSTEM & Administrators.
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
                return None;
            }
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let h = CreateEventW(&raw const sa, 1, 0, name_w.as_ptr());
            LocalFree(sd);
            if h.is_null() {
                None
            } else {
                ResetEvent(h);
                Some(ScopedHandle(h))
            }
        }
    }

    fn find_session_winlogon_pid(console_sid: u32) -> Option<u32> {
        // SAFETY: Enumerates Terminal Services processes to locate `winlogon.exe` in `console_sid`.
        unsafe {
            let mut p_info: *mut WTS_PROCESS_INFOW = ptr::null_mut();
            let mut count: u32 = 0;
            if WTSEnumerateProcessesW(
                WTS_CURRENT_SERVER_HANDLE,
                0,
                1,
                &raw mut p_info,
                &raw mut count,
            ) == 0
                || p_info.is_null()
            {
                return None;
            }
            let mut found = None;
            let entries = std::slice::from_raw_parts(p_info, count as usize);
            for entry in entries {
                if entry.SessionId != console_sid || entry.pProcessName.is_null() {
                    continue;
                }
                let mut len = 0usize;
                while *entry.pProcessName.add(len) != 0 && len < 260 {
                    len += 1;
                }
                let name =
                    String::from_utf16_lossy(std::slice::from_raw_parts(entry.pProcessName, len));
                if name.eq_ignore_ascii_case("winlogon.exe") && entry.ProcessId > 0 {
                    found = Some(entry.ProcessId);
                    break;
                }
            }
            WTSFreeMemory(p_info.cast());
            found
        }
    }

    #[allow(clippy::too_many_lines)]
    fn obtain_session_system_token(session_id: u32) -> Option<ScopedHandle> {
        // SAFETY: Standard Win32 token duplication + `TokenUIAccess = 1` + privilege enablement
        // under LocalSystem. Matches KuKu Remote's battle-tested order:
        // 1. Prefer cloning the interactive console session's `winlogon.exe` primary token so the
        //    spawned agent inherits Session-N's exact WindowStation (`WinSta0`) & Desktop security
        //    context.
        // 2. Fall back to duplicating the service's own `LocalSystem` token with
        //    `SecurityImpersonation` and assigning `TokenSessionId = session_id`.
        // 3. Always set `TokenUIAccess = 1` and enable required privileges on the primary token.
        unsafe {
            let mut self_tok: HANDLE = ptr::null_mut();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &raw mut self_tok,
            ) != 0
                && !self_tok.is_null()
            {
                enable_service_privileges_on(self_tok);
                CloseHandle(self_tok);
            }

            let mut primary_tok: HANDLE = ptr::null_mut();
            let mut token_source = "none";

            if let Some(winlogon_pid) = find_session_winlogon_pid(session_id) {
                let mut proc = OpenProcess(PROCESS_QUERY_INFORMATION, 0, winlogon_pid);
                if proc.is_null() {
                    proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, winlogon_pid);
                }
                if proc.is_null() {
                    append_service_diag_log(
                        "service",
                        &format!(
                            "OpenProcess(winlogon pid={winlogon_pid}) failed: {}",
                            io::Error::last_os_error()
                        ),
                    );
                } else {
                    let proc_guard = ScopedHandle(proc);
                    let mut wl_tok: HANDLE = ptr::null_mut();
                    if OpenProcessToken(
                        proc_guard.0,
                        TOKEN_DUPLICATE | TOKEN_QUERY,
                        &raw mut wl_tok,
                    ) != 0
                        && !wl_tok.is_null()
                    {
                        let wl_guard = ScopedHandle(wl_tok);
                        let mut cand: HANDLE = ptr::null_mut();
                        if DuplicateTokenEx(
                            wl_guard.0,
                            TOKEN_ALL_ACCESS,
                            ptr::null(),
                            SecurityImpersonation,
                            TokenPrimary,
                            &raw mut cand,
                        ) != 0
                            && !cand.is_null()
                        {
                            primary_tok = cand;
                            token_source = "winlogon";
                        } else {
                            append_service_diag_log(
                                "service",
                                &format!(
                                    "DuplicateTokenEx(winlogon pid={winlogon_pid}) failed: {}",
                                    io::Error::last_os_error()
                                ),
                            );
                        }
                    } else {
                        append_service_diag_log(
                            "service",
                            &format!(
                                "OpenProcessToken(winlogon pid={winlogon_pid}) failed: {}",
                                io::Error::last_os_error()
                            ),
                        );
                    }
                }
            }

            if primary_tok.is_null() {
                let mut cur_tok: HANDLE = ptr::null_mut();
                if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &raw mut cur_tok) == 0
                    || cur_tok.is_null()
                {
                    append_service_diag_log(
                        "service",
                        &format!(
                            "OpenProcessToken(self) failed for session {session_id}: {}",
                            io::Error::last_os_error()
                        ),
                    );
                    return None;
                }
                let cur_guard = ScopedHandle(cur_tok);
                let mut cand: HANDLE = ptr::null_mut();
                if DuplicateTokenEx(
                    cur_guard.0,
                    TOKEN_ALL_ACCESS,
                    ptr::null(),
                    SecurityImpersonation,
                    TokenPrimary,
                    &raw mut cand,
                ) == 0
                    || cand.is_null()
                {
                    append_service_diag_log(
                        "service",
                        &format!(
                            "DuplicateTokenEx(self) failed for session {session_id}: {}",
                            io::Error::last_os_error()
                        ),
                    );
                    return None;
                }
                let sid_val = session_id;
                if SetTokenInformation(
                    cand,
                    TokenSessionId,
                    (&raw const sid_val).cast(),
                    size_of::<u32>() as u32,
                ) == 0
                {
                    append_service_diag_log(
                        "service",
                        &format!(
                            "SetTokenInformation(TokenSessionId={session_id}) failed: {}",
                            io::Error::last_os_error()
                        ),
                    );
                    CloseHandle(cand);
                    return None;
                }
                primary_tok = cand;
                token_source = "self_fallback";
            }

            let ui_access: u32 = 1;
            let ui_access_ok = SetTokenInformation(
                primary_tok,
                TokenUIAccess,
                (&raw const ui_access).cast(),
                size_of::<u32>() as u32,
            ) != 0;
            if !ui_access_ok {
                append_service_diag_log(
                    "service",
                    &format!(
                        "SetTokenInformation(TokenUIAccess=1) failed (source={token_source} session={session_id}): {}",
                        io::Error::last_os_error()
                    ),
                );
            }
            enable_service_privileges_on(primary_tok);
            append_service_diag_log(
                "service",
                &format!(
                    "prepared session token: session={session_id} source={token_source} ui_access={ui_access_ok}"
                ),
            );
            Some(ScopedHandle(primary_tok))
        }
    }

    struct RunningSessionAgent {
        session_id: u32,
        process: ScopedHandle,
        stop_event: Option<ScopedHandle>,
        started_at: Instant,
    }

    impl RunningSessionAgent {
        fn is_alive(&self) -> bool {
            // SAFETY: Non-blocking liveness poll on child process handle.
            unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_TIMEOUT }
        }

        fn stop_gracefully(&mut self) {
            if let Some(ref ev) = self.stop_event {
                // SAFETY: Signals the Session-N agent to release held keys and exit cleanly.
                unsafe {
                    SetEvent(ev.0);
                }
            }
            // SAFETY: Waits briefly for graceful agent shutdown; terminates only if wedged.
            unsafe {
                if WaitForSingleObject(self.process.0, 2_000) != WAIT_OBJECT_0 {
                    let _ = TerminateProcess(self.process.0, 0);
                    let _ = WaitForSingleObject(self.process.0, 500);
                }
            }
        }
    }

    fn spawn_session_input_agent(exe: &Path, session_id: u32) -> Option<RunningSessionAgent> {
        let stop_event = create_service_stop_event(session_id);
        let token = obtain_session_system_token(session_id)?;
        let exe_canon = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
        let exe_clean = exe_canon
            .to_string_lossy()
            .strip_prefix(r"\\?\")
            .unwrap_or(&exe_canon.to_string_lossy())
            .to_owned();
        let mut cmdline_w = to_wide_nul(&format!(
            "\"{exe_clean}\" --elevated-input-agent --session-id {session_id}"
        ));
        let mut desktop_w = to_wide_nul(r"winsta0\default");
        let proc_sddl_w = to_wide_nul(service_agent_process_sddl());

        // SAFETY: Spawns our own verified executable as `LocalSystem` (`TokenUIAccess = 1`) inside
        // `session_id` on `winsta0\default`, with a process DACL that keeps full access for
        // SYSTEM/Administrators while allowing Medium-IL `PROCESS_QUERY_LIMITED_INFORMATION`.
        unsafe {
            let mut proc_sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            let proc_sa = if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                proc_sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &raw mut proc_sd,
                ptr::null_mut(),
            ) != 0
                && !proc_sd.is_null()
            {
                Some(SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: proc_sd,
                    bInheritHandle: 0,
                })
            } else {
                None
            };
            let proc_sa_ptr = proc_sa
                .as_ref()
                .map_or(ptr::null(), ptr::from_ref::<SECURITY_ATTRIBUTES>);

            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = desktop_w.as_mut_ptr();
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let ok = CreateProcessAsUserW(
                token.0,
                ptr::null(),
                cmdline_w.as_mut_ptr(),
                proc_sa_ptr,
                ptr::null(),
                0,
                CREATE_NO_WINDOW,
                ptr::null(),
                ptr::null(),
                &raw const si,
                &raw mut pi,
            );
            let create_err = if ok == 0 {
                Some(io::Error::last_os_error())
            } else {
                None
            };
            if !proc_sd.is_null() {
                LocalFree(proc_sd);
            }
            if ok == 0 || pi.hProcess.is_null() {
                append_service_diag_log(
                    "service",
                    &format!(
                        "CreateProcessAsUserW failed session={session_id} exe={exe_clean}: {}",
                        create_err.map_or_else(|| "unknown".to_owned(), |e| e.to_string())
                    ),
                );
                return None;
            }
            if !pi.hThread.is_null() {
                CloseHandle(pi.hThread);
            }
            append_service_diag_log(
                "service",
                &format!(
                    "spawned session input agent pid={} session={session_id}",
                    pi.dwProcessId
                ),
            );
            Some(RunningSessionAgent {
                session_id,
                process: ScopedHandle(pi.hProcess),
                stop_event,
                started_at: Instant::now(),
            })
        }
    }

    unsafe extern "system" fn unbezel_service_main(_argc: u32, _argv: *mut *mut u16) {
        let svc_w = to_wide_nul(ELEVATED_SERVICE_NAME);
        // SAFETY: Registers service control handler with SCM.
        let handle = unsafe {
            RegisterServiceCtrlHandlerExW(
                svc_w.as_ptr(),
                Some(unbezel_service_ctrl_handler),
                ptr::null(),
            )
        };
        if handle.is_null() {
            return;
        }
        SVC_STATUS_HANDLE.store(handle as isize, Ordering::Release);
        SVC_STOP_REQUESTED.store(false, Ordering::Release);
        report_scm_status(SERVICE_START_PENDING, 0, 3_000);

        for priv_name in [
            "SeDebugPrivilege",
            "SeTcbPrivilege",
            "SeAssignPrimaryTokenPrivilege",
            "SeIncreaseQuotaPrivilege",
        ] {
            let _ = enable_token_privilege(priv_name);
        }

        // Auto-reset wake event signaled by SCM control callbacks.
        // SAFETY: Creates unnamed auto-reset event for service supervisor wakeup.
        let wake_raw = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        let _wake_guard = if wake_raw.is_null() {
            None
        } else {
            SVC_WAKE_EVENT.store(wake_raw as isize, Ordering::Release);
            Some(ScopedHandle(wake_raw))
        };

        let controls = SERVICE_ACCEPT_STOP
            | SERVICE_ACCEPT_SHUTDOWN
            | SERVICE_ACCEPT_SESSIONCHANGE
            | SERVICE_ACCEPT_POWEREVENT;
        report_scm_status(SERVICE_RUNNING, controls, 0);
        cleanup_stale_update_staging();

        let self_exe = std::env::current_exe().ok();
        let mut active_agent: Option<RunningSessionAgent> = None;
        let mut consecutive_fast_exits: u32 = 0;
        let mut next_spawn_allowed = Instant::now();

        while !SVC_STOP_REQUESTED.load(Ordering::Acquire) {
            // SAFETY: Queries the currently active interactive console session ID.
            let console_sid = unsafe { WTSGetActiveConsoleSessionId() };

            // Reap exited agent and apply bounded respawn backoff if it died quickly.
            if let Some(ref agent) = active_agent
                && !agent.is_alive()
            {
                let uptime = agent.started_at.elapsed();
                active_agent = None;
                if uptime < Duration::from_secs(5) {
                    consecutive_fast_exits = consecutive_fast_exits.saturating_add(1);
                    let delay_ms = (500u64 << consecutive_fast_exits.min(3)).min(4_000);
                    next_spawn_allowed = Instant::now() + Duration::from_millis(delay_ms);
                } else {
                    consecutive_fast_exits = 0;
                    next_spawn_allowed = Instant::now();
                }
            }

            // Switch agent if active interactive console session changed.
            if let Some(ref mut agent) = active_agent
                && (console_sid == u32::MAX || agent.session_id != console_sid)
            {
                agent.stop_gracefully();
                active_agent = None;
                consecutive_fast_exits = 0;
                next_spawn_allowed = Instant::now();
            }

            if active_agent.is_none()
                && console_sid != u32::MAX
                && Instant::now() >= next_spawn_allowed
                && let Some(ref exe) = self_exe
            {
                if let Some(spawned) = spawn_session_input_agent(exe, console_sid) {
                    active_agent = Some(spawned);
                } else {
                    consecutive_fast_exits = consecutive_fast_exits.saturating_add(1);
                    let delay_ms = (500u64 << consecutive_fast_exits.min(3)).min(4_000);
                    next_spawn_allowed = Instant::now() + Duration::from_millis(delay_ms);
                }
            }

            if wake_raw.is_null() {
                std::thread::sleep(Duration::from_millis(500));
            } else {
                // SAFETY: Bounded 500ms wait on SCM wake event.
                unsafe {
                    WaitForSingleObject(wake_raw, 500);
                }
            }
        }

        if let Some(mut agent) = active_agent.take() {
            agent.stop_gracefully();
        }
        SVC_WAKE_EVENT.store(0, Ordering::Release);
        report_scm_status(SERVICE_STOPPED, 0, 0);
        SVC_STATUS_HANDLE.store(0, Ordering::Release);
    }

    /// Entry point for `unbezel-app.exe --windows-service` launched by Windows SCM as `LocalSystem`.
    pub fn run_windows_service() -> i32 {
        let mut svc_w = to_wide_nul(ELEVATED_SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: svc_w.as_mut_ptr(),
                lpServiceProc: Some(unbezel_service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: ptr::null_mut(),
                lpServiceProc: None,
            },
        ];
        // SAFETY: Standard Win32 SCM service control dispatcher entry point.
        let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        i32::from(ok == 0)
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

    /// Resolves `(wScan, dwFlags)` for a Windows virtual key via `MapVirtualKeyW` so synthetic
    /// `KEYBDINPUT` carries the genuine hardware scan code expected by `LogonUI.exe` and Secure
    /// Desktop credential fields.
    pub fn resolve_keybd_scan_and_flags(vk: u16, extended: bool, key_up: bool) -> (u16, u32) {
        // SAFETY: Read-only Win32 VK-to-scancode layout lookup.
        let mut mapped = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) };
        if mapped == 0 {
            // SAFETY: Fallback read-only Win32 VK-to-scancode lookup.
            mapped = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) };
        }
        build_win_keybd_scan_and_flags(mapped, extended, key_up)
    }

    fn send_key_vk(vk: u16, extended: bool, key_up: bool) -> u64 {
        let (scan, flags) = resolve_keybd_scan_and_flags(vk, extended, key_up);
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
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

    fn query_desktop_name_win32(hdesk: windows::Win32::System::StationsAndDesktops::HDESK) -> Option<String> {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::StationsAndDesktops::{GetUserObjectInformationW, UOI_NAME};

        if hdesk.0.is_null() {
            return None;
        }
        let mut name_buf = [0u16; 128];
        let mut needed = 0u32;
        // SAFETY: Read-only Win32 `GetUserObjectInformationW(UOI_NAME)` on valid desktop handle.
        let ok = unsafe {
            GetUserObjectInformationW(
                HANDLE(hdesk.0),
                UOI_NAME,
                Some(name_buf.as_mut_ptr().cast()),
                (name_buf.len() * size_of::<u16>()) as u32,
                Some(&raw mut needed),
            )
        };
        if ok.is_err() || needed == 0 {
            return None;
        }
        let units = (needed as usize / size_of::<u16>()).min(name_buf.len());
        let trimmed = &name_buf[..units];
        let end = trimmed
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(trimmed.len());
        let name = String::from_utf16_lossy(&trimmed[..end]);
        (!name.is_empty()).then_some(name)
    }

    fn ensure_winsta0_attached() -> bool {
        use windows::Win32::System::StationsAndDesktops::{
            CloseWindowStation, OpenWindowStationW, SetProcessWindowStation,
        };
        use windows::core::PCWSTR;

        const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
        let name_w = to_wide_nul("WinSta0");
        // SAFETY: Attaches the process to interactive `WinSta0` if not already bound.
        unsafe {
            let Ok(hwinsta) = OpenWindowStationW(PCWSTR(name_w.as_ptr()), false, MAXIMUM_ALLOWED)
            else {
                return false;
            };
            let ok = SetProcessWindowStation(hwinsta).is_ok();
            let _ = CloseWindowStation(hwinsta);
            ok
        }
    }

    fn open_active_input_desktop_with_fallback(
        write_access: bool,
    ) -> Option<windows::Win32::System::StationsAndDesktops::HDESK> {
        use windows::Win32::System::StationsAndDesktops::{
            DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, OpenInputDesktop,
        };

        for &mask in win_input_desktop_access_masks(write_access) {
            // SAFETY: Win32 `OpenInputDesktop` returns an owned `HDESK` on success.
            if let Ok(h) = unsafe {
                OpenInputDesktop(
                    DESKTOP_CONTROL_FLAGS(0),
                    false,
                    DESKTOP_ACCESS_FLAGS(mask),
                )
            } {
                return Some(h);
            }
        }
        if ensure_winsta0_attached() {
            for &mask in win_input_desktop_access_masks(write_access) {
                // SAFETY: Retry `OpenInputDesktop` after attaching to `WinSta0`.
                if let Ok(h) = unsafe {
                    OpenInputDesktop(
                        DESKTOP_CONTROL_FLAGS(0),
                        false,
                        DESKTOP_ACCESS_FLAGS(mask),
                    )
                } {
                    return Some(h);
                }
            }
        }
        None
    }

    fn query_active_input_desktop_name() -> Option<String> {
        use windows::Win32::System::StationsAndDesktops::CloseDesktop;

        let h = open_active_input_desktop_with_fallback(false)?;
        let name = query_desktop_name_win32(h);
        // SAFETY: Closes transient desktop probe handle.
        let _ = unsafe { CloseDesktop(h) };
        name
    }

    /// Binds the current thread to the active Windows input desktop (`WinSta0\Default` or
    /// `WinSta0\Winlogon`) and aligns per-thread Per-Monitor DPI V2 AFTER `SetThreadDesktop`.
    /// Returns `Ok(desktop_name)` if already bound or successfully switched, `Err(last_err)` if
    /// `SetThreadDesktop` failed (e.g. `ERROR_BUSY 170`, signaling the caller to respawn a fresh
    /// clean OS thread).
    fn bind_thread_to_active_input_desktop() -> Result<String, io::Error> {
        use windows::Win32::System::StationsAndDesktops::{
            CloseDesktop, GetThreadDesktop, SetThreadDesktop,
        };

        let Some(h_input) = open_active_input_desktop_with_fallback(true) else {
            return Err(io::Error::last_os_error());
        };
        let input_name = query_desktop_name_win32(h_input).unwrap_or_default();
        // SAFETY: Queries current thread's attached desktop name and switches only when needed.
        let switch_res = unsafe {
            let cur_desk = GetThreadDesktop(GetCurrentThreadId());
            let cur_name = cur_desk
                .ok()
                .and_then(query_desktop_name_win32)
                .unwrap_or_default();
            let res = if !input_name.is_empty() && input_name.eq_ignore_ascii_case(&cur_name) {
                Ok(())
            } else {
                SetThreadDesktop(h_input).map_err(|_| io::Error::last_os_error())
            };
            let _ = CloseDesktop(h_input);
            res
        };
        switch_res?;
        // Align per-thread DPI coordinate space AFTER `SetThreadDesktop` so USER32 never blocks
        // desktop attachment with `ERROR_BUSY (170)`.
        // SAFETY: Standard per-thread Win32 DPI awareness context setting.
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        Ok(if input_name.is_empty() {
            "Active".to_owned()
        } else {
            input_name
        })
    }

    fn execute_input_cmd_on_thread(
        cmd: &ElevatedCommand,
        held_keys: &mut Vec<(u16, bool)>,
        held_buttons: &mut Vec<u8>,
    ) -> u64 {
        match cmd {
            ElevatedCommand::MoveDelta { dx, dy } => {
                send_mouse_input(*dx, *dy, 0, MOUSEEVENTF_MOVE)
            }
            ElevatedCommand::WarpAbsolute { norm_x, norm_y } => send_mouse_input(
                *norm_x,
                *norm_y,
                0,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            ),
            ElevatedCommand::Scroll { dx_wheel, dy_wheel } => {
                let mut failed = 0u64;
                if *dy_wheel != 0 {
                    failed = failed.saturating_add(send_mouse_input(
                        0,
                        0,
                        *dy_wheel as u32,
                        MOUSEEVENTF_WHEEL,
                    ));
                }
                if *dx_wheel != 0 {
                    failed = failed.saturating_add(send_mouse_input(
                        0,
                        0,
                        *dx_wheel as u32,
                        MOUSEEVENTF_HWHEEL,
                    ));
                }
                failed
            }
            ElevatedCommand::Key {
                vk,
                extended,
                key_up,
            } => {
                let failed = send_key_vk(*vk, *extended, *key_up);
                // Only mutate held tracking after confirmed SendInput success so failed
                // releases stay tracked and get retried by ReleaseAll / shutdown cleanup.
                if failed == 0 {
                    if *key_up {
                        held_keys.retain(|&(k, ext)| !(k == *vk && ext == *extended));
                    } else if !held_keys.contains(&(*vk, *extended)) {
                        held_keys.push((*vk, *extended));
                    }
                }
                failed
            }
            ElevatedCommand::MouseButton {
                button_code,
                button_up,
            } => {
                let failed = send_button_code(*button_code, *button_up);
                if failed == 0 {
                    if *button_up {
                        held_buttons.retain(|&b| b != *button_code);
                    } else if !held_buttons.contains(button_code) {
                        held_buttons.push(*button_code);
                    }
                }
                failed
            }
            ElevatedCommand::TypeUnicode { utf16_units } => send_unicode_units(utf16_units),
            ElevatedCommand::ReleaseAll => release_all_held(held_keys, held_buttons),
            ElevatedCommand::SendSas => {
                let mut failed = release_all_held(held_keys, held_buttons);
                if !invoke_send_sas_local() {
                    failed = failed.saturating_add(1);
                }
                failed
            }
            ElevatedCommand::WakeNudge => {
                u64::from(crate::win::workspace::try_local_atomic_wake_nudge().is_err())
            }
            ElevatedCommand::Ping | ElevatedCommand::Shutdown => 0,
        }
    }

    enum InputDispatchOutcome {
        Done(u64),
        NeedRespawn,
    }

    struct InputDispatchReq {
        cmd: ElevatedCommand,
        reply: mpsc::SyncSender<InputDispatchOutcome>,
    }

    struct DesktopInputWorker {
        bound_desktop: String,
        tx: Option<mpsc::SyncSender<InputDispatchReq>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl DesktopInputWorker {
        fn spawn() -> Option<Self> {
            let (req_tx, req_rx) = mpsc::sync_channel::<InputDispatchReq>(32);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<String, String>>(1);
            let handle = std::thread::Builder::new()
                .name("unbezel-desktop-input".to_owned())
                .spawn(move || {
                    let initial_bind = match bind_thread_to_active_input_desktop() {
                        Ok(name) => {
                            let _ = ready_tx.send(Ok(name.clone()));
                            name
                        }
                        Err(err) => {
                            let msg = format!("initial desktop bind failed: {err}");
                            append_service_diag_log("input", &msg);
                            let _ = ready_tx.send(Err(msg));
                            // Continue anyway so commands still attempt SendInput on inherited desktop.
                            String::new()
                        }
                    };

                    let mut bound_desktop = initial_bind;
                    let mut held_keys: Vec<(u16, bool)> = Vec::with_capacity(16);
                    let mut held_buttons: Vec<u8> = Vec::with_capacity(8);
                    let mut last_err_log_at: Option<Instant> = None;

                    while let Ok(req) = req_rx.recv() {
                        let failed =
                            execute_input_cmd_on_thread(&req.cmd, &mut held_keys, &mut held_buttons);
                        if failed == 0 {
                            let _ = req.reply.send(InputDispatchOutcome::Done(0));
                            continue;
                        }

                        let first_err = io::Error::last_os_error();
                        // On SendInput failure, immediately re-sync active desktop and retry once.
                        // If `SetThreadDesktop` fails (e.g. `ERROR_BUSY 170` after Default<->Winlogon
                        // transition), release held keys here and ask dispatcher for a fresh clean thread.
                        match bind_thread_to_active_input_desktop() {
                            Ok(new_desk) => {
                                if !new_desk.eq_ignore_ascii_case(&bound_desktop) {
                                    append_service_diag_log(
                                        "input",
                                        &format!(
                                            "rebound desktop inline: {bound_desktop} -> {new_desk}"
                                        ),
                                    );
                                    bound_desktop = new_desk;
                                }
                                let retry_failed = execute_input_cmd_on_thread(
                                    &req.cmd,
                                    &mut held_keys,
                                    &mut held_buttons,
                                );
                                if retry_failed > 0
                                    && last_err_log_at
                                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
                                {
                                    last_err_log_at = Some(Instant::now());
                                    let retry_err = io::Error::last_os_error();
                                    append_service_diag_log(
                                        "input",
                                        &format!(
                                            "SendInput failed after desktop sync (desktop={bound_desktop} first_err={first_err} retry_err={retry_err})"
                                        ),
                                    );
                                }
                                let _ = req.reply.send(InputDispatchOutcome::Done(retry_failed));
                            }
                            Err(bind_err) => {
                                append_service_diag_log(
                                    "input",
                                    &format!(
                                        "desktop rebind requires fresh thread (desktop={bound_desktop} send_err={first_err} bind_err={bind_err})"
                                    ),
                                );
                                let _ = release_all_held(&mut held_keys, &mut held_buttons);
                                let _ = req.reply.send(InputDispatchOutcome::NeedRespawn);
                                return;
                            }
                        }
                    }

                    let _ = release_all_held(&mut held_keys, &mut held_buttons);
                })
                .ok()?;

            let bound_desktop = match ready_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(name)) => name,
                _ => String::new(),
            };
            Some(Self {
                bound_desktop,
                tx: Some(req_tx),
                handle: Some(handle),
            })
        }

        fn send_cmd(&self, cmd: ElevatedCommand) -> Option<InputDispatchOutcome> {
            let tx = self.tx.as_ref()?;
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            tx.send(InputDispatchReq {
                cmd,
                reply: reply_tx,
            })
            .ok()?;
            reply_rx.recv_timeout(Duration::from_secs(2)).ok()
        }

        fn stop(mut self) {
            self.tx.take();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    impl Drop for DesktopInputWorker {
        fn drop(&mut self) {
            self.tx.take();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    /// Supervises a clean dedicated OS input thread bound to the live active input desktop
    /// (`Default` or `Winlogon`). Automatically respawns onto a fresh thread whenever Windows
    /// switches desktops or `SetThreadDesktop` reports `ERROR_BUSY (170)`.
    struct DesktopInputDispatcher {
        worker: Option<DesktopInputWorker>,
        last_desktop_check: Instant,
    }

    impl DesktopInputDispatcher {
        fn new() -> Self {
            Self {
                worker: DesktopInputWorker::spawn(),
                last_desktop_check: Instant::now(),
            }
        }

        fn respawn_worker(&mut self) {
            if let Some(old) = self.worker.take() {
                old.stop();
            }
            self.worker = DesktopInputWorker::spawn();
            self.last_desktop_check = Instant::now();
        }

        fn maybe_refresh_desktop(&mut self, cmd: &ElevatedCommand) {
            if self.last_desktop_check.elapsed() < input_desktop_refresh_interval(cmd) {
                return;
            }
            self.last_desktop_check = Instant::now();
            if let Some(active_name) = query_active_input_desktop_name()
                && let Some(ref w) = self.worker
                && needs_input_desktop_rebind(&w.bound_desktop, &active_name)
            {
                append_service_diag_log(
                    "input",
                    &format!(
                        "active input desktop switched ({} -> {active_name}); respawning clean input thread",
                        if w.bound_desktop.is_empty() {
                            "<unbound>"
                        } else {
                            &w.bound_desktop
                        }
                    ),
                );
                self.respawn_worker();
            }
        }

        fn dispatch(&mut self, cmd: ElevatedCommand) -> u64 {
            self.maybe_refresh_desktop(&cmd);
            if self.worker.is_none() {
                self.respawn_worker();
            }
            if let Some(ref w) = self.worker {
                match w.send_cmd(cmd.clone()) {
                    Some(InputDispatchOutcome::Done(failed)) => return failed,
                    Some(InputDispatchOutcome::NeedRespawn) | None => {}
                }
            }
            self.respawn_worker();
            if let Some(ref w) = self.worker
                && let Some(InputDispatchOutcome::Done(failed)) = w.send_cmd(cmd)
            {
                return failed;
            }
            1
        }

        fn shutdown(&mut self) {
            if let Some(old) = self.worker.take() {
                old.stop();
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
    ConnectElevatedError, ElevatedCaptureClient, ElevatedPipeClient, current_user_sid,
    invoke_send_sas_local, is_active_input_desktop_inaccessible, is_process_elevated,
    is_scheduled_task_installed, protected_helper_dir, protected_helper_exe_path,
    protected_update_staging_root, query_windows_service_status,
    refresh_service_from_verified_binary, relaunch_deelevated, relaunch_deelevated_in_session,
    request_signed_service_update, resolve_keybd_scan_and_flags,
    run_elevated_input_agent, run_elevated_input_helper, run_ensure_windows_service_cli,
    run_remove_elevated_helper_cli, run_remove_windows_service_cli, run_setup_elevated_helper_cli,
    run_windows_service, shell_execute_runas_detached, start_windows_service_and_wait,
    stop_windows_service_and_wait, trigger_ensure_windows_service_uac,
    trigger_remove_scheduled_task_uac, trigger_remove_windows_service_uac,
    trigger_setup_scheduled_task_uac, verify_protected_update_job,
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

/// Computes unlocked `WH_MOUSE_LL` pointer `(dx, dy)` and the next clamped `(last_x, last_y)`
/// in virtual-desktop-relative coordinates.
///
/// Windows `WH_MOUSE_LL` delivers the unclamped tentative cursor coordinate (`info.pt`) BEFORE
/// `win32k` clips it against the outer display border. Diffing against the raw unclamped previous
/// `info.pt` causes consecutive outward pushes against an outer edge (e.g. `y = -4` then `y = -2`)
/// to invert sign (`dy = -2 - (-4) = +2.0`), spuriously cancelling edge dwell with `inward_delta`.
///
/// Using the pre-move OS-clamped cursor position (`cur_rel` from `GetCursorPos`) whenever it
/// differs from `(x, y)` handles both virtual-desktop edges and concave L-shaped monitor borders;
/// falling back to a clamped `last_rel` keeps delta signs non-inverting even when `GetCursorPos`
/// is unavailable or already reflects `(x, y)`.
pub fn compute_win_unlocked_pointer_delta(
    x: i32,
    y: i32,
    cur_rel: Option<(i32, i32)>,
    last_rel: Option<(i32, i32)>,
    virt_w: i32,
    virt_h: i32,
) -> ((f32, f32), (i32, i32)) {
    let clamped_x = x.clamp(0, virt_w.saturating_sub(1).max(0));
    let clamped_y = y.clamp(0, virt_h.saturating_sub(1).max(0));
    let base = match cur_rel {
        Some(cur) if cur != (x, y) => Some(cur),
        _ => last_rel,
    };
    let delta = match base {
        Some((bx, by)) => ((x - bx) as f32, (y - by) as f32),
        None => (0.0, 0.0),
    };
    (delta, (clamped_x, clamped_y))
}

/// Win32 `WS_CAPTION` style bit (`0x00C0_0000`) mirrored here for cross-platform unit testing.
pub const WIN_STYLE_CAPTION: u32 = 0x00C0_0000;

/// Classifies whether a foreground Win32 window is a genuine fullscreen application (e.g.
/// exclusive/borderless game or video player) rather than the Windows desktop shell (`Progman`,
/// `WorkerW`, taskbar) or a standard titled window filling the monitor.
///
/// Keeping this pure allows full unit testing on non-Windows CI hosts.
pub fn classify_windows_fullscreen(
    rect: (i32, i32, i32, i32),
    screen_w: i32,
    screen_h: i32,
    class_name: &str,
    style: u32,
    is_shell_or_desktop: bool,
) -> bool {
    if is_shell_or_desktop || screen_w <= 0 || screen_h <= 0 {
        return false;
    }
    if matches!(
        class_name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "ApplicationManager_DesktopShellWindow"
            | "Windows.UI.Core.CoreWindow"
    ) {
        return false;
    }
    // Standard titled windows (`WS_CAPTION`) that happen to span the display (e.g. maximized app
    // with auto-hidden taskbar) are NOT exclusive/borderless fullscreen apps.
    if (style & WIN_STYLE_CAPTION) == WIN_STYLE_CAPTION {
        return false;
    }
    let (left, top, right, bottom) = rect;
    (right - left) >= screen_w && (bottom - top) >= screen_h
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
            ElevatedCommand::WakeNudge,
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
    fn win_unlocked_pointer_delta_never_inverts_sign_on_edge_overshoot() {
        let (vw, vh) = (1920, 1080);

        // Top-edge overshoot with GetCursorPos clamped at y = 0:
        // Pushing UP with raw tentative y = -4, then -2, then -1 must ALWAYS report negative dy.
        let mut last = Some((960, 0));
        for &(raw_y, expected_dy) in &[(-4, -4.0), (-2, -2.0), (-1, -1.0), (0, 0.0)] {
            let ((dx, dy), next_last) =
                compute_win_unlocked_pointer_delta(960, raw_y, Some((960, 0)), last, vw, vh);
            assert_eq!(dx, 0.0);
            assert_eq!(dy, expected_dy, "raw_y={raw_y} must preserve outward sign");
            assert_eq!(next_last, (960, 0));
            last = Some(next_last);
        }

        // Same sequence when GetCursorPos is unavailable (cur_rel = None): clamped `last` still
        // prevents `-2 - (-4) = +2` sign inversion across all four outer edges.
        let mut last_top = Some((960, 0));
        for &(raw_y, expected_dy) in &[(-44, -44.0), (-2, -2.0), (-1, -1.0)] {
            let ((_, dy), next_last) =
                compute_win_unlocked_pointer_delta(960, raw_y, None, last_top, vw, vh);
            assert_eq!(dy, expected_dy);
            assert_eq!(next_last, (960, 0));
            last_top = Some(next_last);
        }

        // Right-edge overshoot (`x > vw - 1`): x = 1928 then 1921 must both emit positive dx.
        let ((dx1, _), last_r) = compute_win_unlocked_pointer_delta(
            1928,
            540,
            Some((1919, 540)),
            Some((1919, 540)),
            vw,
            vh,
        );
        assert_eq!(dx1, 9.0);
        assert_eq!(last_r, (1919, 540));
        let ((dx2, _), last_r2) =
            compute_win_unlocked_pointer_delta(1921, 540, None, Some(last_r), vw, vh);
        assert_eq!(dx2, 2.0);
        assert_eq!(last_r2, (1919, 540));

        // Concave L-shaped multi-monitor outer edge (Monitor 1 top starts at y = 360 inside a
        // 3840x1440 virtual desktop): GetCursorPos stays clamped at y = 360 while tentative y = 356, 358.
        let ((_, dy_l1), _) = compute_win_unlocked_pointer_delta(
            2880,
            356,
            Some((2880, 360)),
            Some((2880, 360)),
            3840,
            1440,
        );
        let ((_, dy_l2), _) = compute_win_unlocked_pointer_delta(
            2880,
            358,
            Some((2880, 360)),
            Some((2880, 356)),
            3840,
            1440,
        );
        assert_eq!(dy_l1, -4.0);
        assert_eq!(dy_l2, -2.0);

        // Genuine inward retreat from top edge (y = 0 -> y = 3) immediately reports positive dy.
        let ((_, dy_retreat), next_retreat) =
            compute_win_unlocked_pointer_delta(960, 3, Some((960, 0)), Some((960, 0)), vw, vh);
        assert_eq!(dy_retreat, 3.0);
        assert_eq!(next_retreat, (960, 3));

        // When OS already updated GetCursorPos to (x, y) before hook (e.g. RDP/touch), fall back
        // to `last_rel` so interior movement delta is not lost.
        let ((dx_rdp, dy_rdp), next_rdp) = compute_win_unlocked_pointer_delta(
            512,
            408,
            Some((512, 408)),
            Some((500, 400)),
            vw,
            vh,
        );
        assert_eq!((dx_rdp, dy_rdp), (12.0, 8.0));
        assert_eq!(next_rdp, (512, 408));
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

    #[test]
    fn windows_service_pipe_sddl_and_protected_install_path_validation() {
        assert_eq!(
            service_pipe_name_for_session(1),
            r"\\.\pipe\unbezel-input-service-s1"
        );
        assert_eq!(
            service_agent_stop_event_name(2),
            r"Global\UnbezelInputAgentStop-s2"
        );
        assert!(service_pipe_sddl().starts_with("O:SY"));
        assert!(service_pipe_sddl().contains("SY"));
        assert!(service_pipe_sddl().contains("BA"));
        assert!(service_pipe_sddl().contains("S:(ML;;NW;;;ME)"));
        assert_eq!(
            service_agent_process_sddl(),
            "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x1000;;;AU)"
        );
        assert_eq!(service_stop_event_sddl(), "D:(A;;GA;;;SY)(A;;GA;;;BA)");
        assert_eq!(
            win_input_desktop_access_masks(true),
            &[0x1000_0000, 0x01FF, 0x0089, 0x0081]
        );
        assert_eq!(
            win_input_desktop_access_masks(false),
            &[0x0001, 0x01FF, 0x1000_0000]
        );

        assert!(is_admin_protected_install_path(
            r"C:\Program Files\Unbezel\unbezel-app.exe",
            "C:"
        ));
        assert!(is_admin_protected_install_path(
            r"\\?\C:\Program Files (x86)\Unbezel\unbezel-app.exe",
            "C:\\"
        ));
        assert!(is_admin_protected_install_path(
            r"C:\ProgramData\Unbezel\elevated\unbezel-helper.exe",
            "C:"
        ));
        assert!(!is_admin_protected_install_path(
            r"C:\Users\alice\AppData\Local\Programs\Unbezel\unbezel-app.exe",
            "C:"
        ));
        assert!(!is_admin_protected_install_path(
            r"C:\Program Files\..\Users\alice\unbezel-app.exe",
            "C:"
        ));
        assert!(!is_admin_protected_install_path(
            r"D:\Program Files\Unbezel\unbezel-app.exe",
            "C:"
        ));
    }

    #[test]
    fn classify_windows_fullscreen_ignores_desktop_shell_and_titled_windows() {
        let full = (0, 0, 5120, 1440);
        assert!(!classify_windows_fullscreen(full, 5120, 1440, "Progman", 0, false));
        assert!(!classify_windows_fullscreen(full, 5120, 1440, "WorkerW", 0, false));
        assert!(!classify_windows_fullscreen(
            full,
            5120,
            1440,
            "Shell_TrayWnd",
            0,
            false
        ));
        assert!(!classify_windows_fullscreen(full, 5120, 1440, "SomeApp", 0, true));
        // Maximized window with standard title bar (`WS_CAPTION`) is NOT exclusive fullscreen.
        assert!(!classify_windows_fullscreen(
            full,
            5120,
            1440,
            "Chrome_WidgetWin_1",
            WIN_STYLE_CAPTION,
            false
        ));
        // True borderless fullscreen game / media player (no WS_CAPTION) IS fullscreen.
        assert!(classify_windows_fullscreen(
            full,
            5120,
            1440,
            "UnrealWindow",
            0x8000_0000,
            false
        ));
        // Non-fullscreen borderless window smaller than screen is NOT fullscreen.
        assert!(!classify_windows_fullscreen(
            (100, 100, 1920, 1080),
            5120,
            1440,
            "UnrealWindow",
            0x8000_0000,
            false
        ));
    }

    #[test]
    fn keybd_scan_and_flags_populates_hardware_scancode_and_extended_bits() {
        // Normal alphanumeric key (e.g. VK_A -> scan 0x1E) down & up.
        assert_eq!(build_win_keybd_scan_and_flags(0x001E, false, false), (0x1E, 0));
        assert_eq!(
            build_win_keybd_scan_and_flags(0x001E, false, true),
            (0x1E, WIN_KEYEVENTF_KEYUP)
        );
        // Extended key returned by MAPVK_VK_TO_VSC_EX (e.g. VK_DELETE -> 0xE053) promotes EXTENDEDKEY.
        assert_eq!(
            build_win_keybd_scan_and_flags(0xE053, false, false),
            (0x53, WIN_KEYEVENTF_EXTENDEDKEY)
        );
        assert_eq!(
            build_win_keybd_scan_and_flags(0xE053, false, true),
            (0x53, WIN_KEYEVENTF_EXTENDEDKEY | WIN_KEYEVENTF_KEYUP)
        );
        // Explicit extended=true preserved even when scancode lookup returns 0.
        assert_eq!(
            build_win_keybd_scan_and_flags(0, true, false),
            (0, WIN_KEYEVENTF_EXTENDEDKEY)
        );
        // Pause key (0xE11D) keeps low scan byte without falsely setting 0xE0 extended flag.
        assert_eq!(build_win_keybd_scan_and_flags(0xE11D, false, false), (0x1D, 0));
    }

    #[test]
    fn input_desktop_rebind_recovers_from_empty_bind_and_uses_tight_key_cadence() {
        assert!(needs_input_desktop_rebind("", "Winlogon"));
        assert!(needs_input_desktop_rebind("Default", "Winlogon"));
        assert!(needs_input_desktop_rebind("Winlogon", "Default"));
        assert!(!needs_input_desktop_rebind("Winlogon", "winlogon"));
        assert!(!needs_input_desktop_rebind("Default", ""));

        assert_eq!(
            input_desktop_refresh_interval(&ElevatedCommand::Key {
                vk: 0x41,
                extended: false,
                key_up: false,
            }),
            std::time::Duration::from_millis(20)
        );
        assert_eq!(
            input_desktop_refresh_interval(&ElevatedCommand::MouseButton {
                button_code: 0,
                button_up: false,
            }),
            std::time::Duration::from_millis(20)
        );
        assert_eq!(
            input_desktop_refresh_interval(&ElevatedCommand::SendSas),
            std::time::Duration::from_millis(20)
        );
        assert_eq!(
            input_desktop_refresh_interval(&ElevatedCommand::MoveDelta { dx: 4, dy: -2 }),
            std::time::Duration::from_millis(150)
        );
    }

    #[test]
    fn elevated_capture_pipe_framing_and_monitor_selection_roundtrip() {
        assert_eq!(
            service_capture_pipe_name_for_session(1),
            r"\\.\pipe\unbezel-capture-service-s1"
        );

        let mut wire = Vec::new();
        encode_capture_request(
            ElevatedCaptureRequest::CaptureDisplay {
                display_index: 1,
                max_width: 2560,
            },
            &mut wire,
        );
        let mut req_cur = Cursor::new(wire.clone());
        assert_eq!(
            read_capture_request(&mut req_cur).unwrap(),
            ElevatedCaptureRequest::CaptureDisplay {
                display_index: 1,
                max_width: 2560,
            }
        );

        encode_capture_request(ElevatedCaptureRequest::Shutdown, &mut wire);
        let mut shut_cur = Cursor::new(wire);
        assert_eq!(
            read_capture_request(&mut shut_cur).unwrap(),
            ElevatedCaptureRequest::Shutdown
        );

        // Response Ok roundtrip.
        let frame = ElevatedCapturedFrame {
            width: 2,
            height: 2,
            bgra: vec![0x10, 0x20, 0x30, 0xFF, 0x40, 0x50, 0x60, 0xFF, 1, 2, 3, 255, 4, 5, 6, 255],
        };
        let mut resp_buf = Vec::new();
        encode_capture_response(&Ok(frame.clone()), &mut resp_buf).unwrap();
        let mut resp_cur = Cursor::new(resp_buf);
        assert_eq!(read_capture_response(&mut resp_cur).unwrap(), Ok(frame));

        // Response Err roundtrip including multibyte UTF-8 clamping safety.
        let long_cn = "安全桌面采集失败".repeat(200);
        let mut err_buf = Vec::new();
        encode_capture_response(&Err(long_cn), &mut err_buf).unwrap();
        let mut err_cur = Cursor::new(err_buf);
        let decoded_err = read_capture_response(&mut err_cur)
            .unwrap()
            .expect_err("expected Err response");
        assert!(decoded_err.len() <= MAX_ELEVATED_CAPTURE_ERR_BYTES);
        assert!(decoded_err.starts_with("安全桌面采集失败"));

        // Invalid dimensions/length rejected cleanly.
        let bad_frame = ElevatedCapturedFrame {
            width: 4,
            height: 4,
            bgra: vec![0u8; 8],
        };
        assert!(encode_capture_response(&Ok(bad_frame), &mut Vec::new()).is_err());

        // Canonical monitor ordering puts primary (0,0) first, then ascending (left, top).
        let monitors = [
            CaptureMonitorRect {
                left: 2560,
                top: 0,
                width: 2560,
                height: 1440,
            },
            CaptureMonitorRect {
                left: -1920,
                top: 0,
                width: 1920,
                height: 1080,
            },
            CaptureMonitorRect {
                left: 0,
                top: 0,
                width: 2560,
                height: 1440,
            },
        ];
        assert_eq!(select_canonical_capture_monitor(&monitors, 0), Some(monitors[2]));
        assert_eq!(select_canonical_capture_monitor(&monitors, 1), Some(monitors[1]));
        assert_eq!(select_canonical_capture_monitor(&monitors, 2), Some(monitors[0]));
        assert_eq!(select_canonical_capture_monitor(&monitors, 9), Some(monitors[2]));

        assert_eq!(compute_capture_scaled_dims(2560, 1440, 2560), (2560, 1440));
        assert_eq!(compute_capture_scaled_dims(2560, 1440, 1280), (1280, 720));
        assert_eq!(compute_capture_scaled_dims(2560, 1440, 0), (2560, 1440));
    }

    #[test]
    fn elevated_signed_update_pipe_framing_and_validation_enforces_strict_bounds() {
        assert_eq!(
            service_update_pipe_name_for_session(1),
            r"\\.\pipe\unbezel-update-service-s1"
        );

        let valid = ElevatedUpdateRequest {
            archive_path: r"C:\Users\admin\.unbezel\updates\v0.3.1\unbezel-0.3.1.zip".to_owned(),
            archive_ext: "zip".to_owned(),
            version: "0.3.1".to_owned(),
            platform_key: "windows-x86_64".to_owned(),
            signature_b64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==".to_owned(),
        };
        let mut wire = Vec::new();
        encode_update_request(&valid, &mut wire).expect("valid update request");
        let mut cur = Cursor::new(wire);
        assert_eq!(read_update_request(&mut cur).unwrap(), valid);

        // Reject unsupported archive formats (including .exe/.bat), non-Windows platform, empty signature, and NUL byte.
        for unsupported in ["exe", "bat", "tar.gz"] {
            let mut bad_ext = valid.clone();
            bad_ext.archive_ext = unsupported.to_owned();
            assert!(validate_elevated_update_request(&bad_ext).is_err());
        }

        let mut bad_plat = valid.clone();
        bad_plat.platform_key = "darwin-aarch64".to_owned();
        assert!(validate_elevated_update_request(&bad_plat).is_err());

        let mut bad_sig = valid.clone();
        bad_sig.signature_b64 = "   ".to_owned();
        assert!(validate_elevated_update_request(&bad_sig).is_err());

        let mut bad_path = valid.clone();
        bad_path.archive_path = "C:\\evil\0.zip".to_owned();
        assert!(validate_elevated_update_request(&bad_path).is_err());

        // Response Ok and Err roundtrip.
        let mut ok_wire = Vec::new();
        encode_update_response(&Ok(()), &mut ok_wire);
        assert_eq!(read_update_response(&mut Cursor::new(ok_wire)).unwrap(), Ok(()));

        let mut err_wire = Vec::new();
        let long_err = "签名校验失败".repeat(400);
        encode_update_response(&Err(long_err), &mut err_wire);
        let err = read_update_response(&mut Cursor::new(err_wire))
            .unwrap()
            .expect_err("expected Err");
        assert!(err.len() <= MAX_ELEVATED_UPDATE_RESP_BYTES);
        assert!(err.starts_with("签名校验失败"));
    }
}
