//! Cross-platform global shortcut listener for Unbezel Unified Workspace.
//!
//! Provides a lightweight, non-panicking global hotkey manager supporting macOS (Carbon
//! `RegisterEventHotKey`, requiring zero Accessibility permission) and Windows (dedicated Win32
//! `RegisterHotKey` message-pump thread). OS conflicts or missing permissions degrade gracefully
//! to [`ShortcutRegisterOutcome::Unavailable`] without ever failing app startup.
//!
//! All OS-specific `unsafe` FFI is confined to `mac` and `win`; this module is 100% safe Rust.

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, mpsc},
    time::{SystemTime, UNIX_EPOCH},
};

use unbezel_proto::KeyCode;

/// Logical action identifiers for Unbezel workspace global shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GlobalShortcutId {
    /// Opens the global Space Switcher overlay (default: `Option+Space` / `Alt+Space`).
    SpaceSwitcher,
    /// Toggles Desk (同桌态) vs Portable (随身态) workspace mode (default: `Cmd/Ctrl+Shift+M`).
    ToggleWorkspaceMode,
    /// Pulls a remote device screen into full-screen slide-in or pushes it back (default: `Cmd/Ctrl+Shift+S`).
    PullRemoteScreen,
    /// Extensible caller-defined shortcut slot.
    Custom(u32),
}

impl GlobalShortcutId {
    /// Returns the platform-appropriate default key binding for built-in workspace actions.
    pub const fn default_shortcut(self) -> Option<GlobalShortcut> {
        match self {
            Self::SpaceSwitcher => Some(GlobalShortcut::new(ShortcutModifiers::ALT, KeyCode::Space)),
            Self::ToggleWorkspaceMode => Some(GlobalShortcut::new(
                ShortcutModifiers::PRIMARY_SHIFT,
                KeyCode::KeyM,
            )),
            Self::PullRemoteScreen => Some(GlobalShortcut::new(
                ShortcutModifiers::PRIMARY_SHIFT,
                KeyCode::KeyS,
            )),
            Self::Custom(_) => None,
        }
    }
}

/// Modifier key combination for a [`GlobalShortcut`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ShortcutModifiers {
    /// Control key (`Control` on macOS, `Ctrl` on Windows).
    pub ctrl: bool,
    /// Alternate key (`Option` on macOS, `Alt` on Windows).
    pub alt: bool,
    /// Shift key.
    pub shift: bool,
    /// Meta/Super key (`Command` on macOS, `Win` on Windows).
    pub meta: bool,
}

impl ShortcutModifiers {
    /// Empty modifier set.
    pub const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
        meta: false,
    };

    /// `Option` on macOS / `Alt` on Windows.
    pub const ALT: Self = Self {
        ctrl: false,
        alt: true,
        shift: false,
        meta: false,
    };

    /// Platform primary modifier (`Command` on macOS, `Ctrl` on Windows) combined with `Shift`.
    pub const PRIMARY_SHIFT: Self = Self {
        ctrl: !cfg!(target_os = "macos"),
        alt: false,
        shift: true,
        meta: cfg!(target_os = "macos"),
    };

    /// Returns `true` when no modifier keys are enabled.
    pub const fn is_empty(self) -> bool {
        !self.ctrl && !self.alt && !self.shift && !self.meta
    }
}

/// Complete global hotkey definition (`modifiers + key`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlobalShortcut {
    pub modifiers: ShortcutModifiers,
    pub key: KeyCode,
}

impl GlobalShortcut {
    /// Creates a new global shortcut binding.
    pub const fn new(modifiers: ShortcutModifiers, key: KeyCode) -> Self {
        Self { modifiers, key }
    }

    /// Validates that this binding is safe to register globally (non-modifier primary key,
    /// and either at least one modifier or an F1..=F12 function key so plain typing is never hijacked).
    pub const fn validate(self) -> Result<(), &'static str> {
        if is_modifier_key(self.key) {
            return Err("global shortcut primary key cannot be a modifier key");
        }
        if matches!(self.key, KeyCode::Unknown(_)) {
            return Err("global shortcut key is unknown");
        }
        if self.modifiers.is_empty() && !is_function_key(self.key) {
            return Err("global shortcut requires at least one modifier unless using F1..F12");
        }
        Ok(())
    }
}

const fn is_modifier_key(key: KeyCode) -> bool {
    matches!(
        key,
        KeyCode::ShiftLeft
            | KeyCode::ShiftRight
            | KeyCode::ControlLeft
            | KeyCode::ControlRight
            | KeyCode::AltLeft
            | KeyCode::AltRight
            | KeyCode::MetaLeft
            | KeyCode::MetaRight
            | KeyCode::CapsLock
    )
}

const fn is_function_key(key: KeyCode) -> bool {
    matches!(
        key,
        KeyCode::F1
            | KeyCode::F2
            | KeyCode::F3
            | KeyCode::F4
            | KeyCode::F5
            | KeyCode::F6
            | KeyCode::F7
            | KeyCode::F8
            | KeyCode::F9
            | KeyCode::F10
            | KeyCode::F11
            | KeyCode::F12
    )
}

/// Event emitted when a registered global shortcut is triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalShortcutEvent {
    pub id: GlobalShortcutId,
    pub shortcut: GlobalShortcut,
    pub timestamp_ms: u64,
}

/// Non-fatal result of attempting to register a global shortcut with the host OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutRegisterOutcome {
    /// Successfully registered with the OS hotkey listener.
    Registered,
    /// Could not be registered (OS conflict, reserved binding, unsupported key, or permission).
    /// Callers can surface a gentle status hint without aborting startup.
    Unavailable(String),
}

impl ShortcutRegisterOutcome {
    /// Returns `true` when registration succeeded.
    pub const fn is_registered(&self) -> bool {
        matches!(self, Self::Registered)
    }
}

/// Callback invoked whenever a global shortcut fires.
pub type GlobalShortcutCallback = Arc<dyn Fn(GlobalShortcutEvent) + Send + Sync>;

pub(crate) fn current_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[derive(Debug)]
enum OsHotkeyBackend {
    #[cfg(target_os = "macos")]
    Mac(crate::mac::workspace::MacHotkeyBackend),
    #[cfg(target_os = "windows")]
    Win(crate::win::workspace::WinHotkeyBackend),
    #[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
    InMemory,
}

impl OsHotkeyBackend {
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows")),
        allow(clippy::needless_pass_by_value)
    )]
    fn new(callback: GlobalShortcutCallback) -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Mac(crate::mac::workspace::MacHotkeyBackend::new(callback))
        }
        #[cfg(target_os = "windows")]
        {
            Self::Win(crate::win::workspace::WinHotkeyBackend::new(callback))
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = callback;
            Self::InMemory
        }
    }

    #[cfg_attr(
        not(any(target_os = "macos", target_os = "windows")),
        allow(clippy::unnecessary_wraps)
    )]
    fn register(
        &mut self,
        id: GlobalShortcutId,
        shortcut: GlobalShortcut,
    ) -> Result<(), String> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Mac(b) => b.register(id, shortcut),
            #[cfg(target_os = "windows")]
            Self::Win(b) => b.register(id, shortcut),
            #[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
            Self::InMemory => {
                let _ = (id, shortcut);
                Ok(())
            }
        }
    }

    fn unregister(&mut self, id: GlobalShortcutId) {
        match self {
            #[cfg(target_os = "macos")]
            Self::Mac(b) => b.unregister(id),
            #[cfg(target_os = "windows")]
            Self::Win(b) => b.unregister(id),
            #[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
            Self::InMemory => {
                let _ = id;
            }
        }
    }

    fn unregister_all(&mut self) {
        match self {
            #[cfg(target_os = "macos")]
            Self::Mac(b) => b.unregister_all(),
            #[cfg(target_os = "windows")]
            Self::Win(b) => b.unregister_all(),
            #[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
            Self::InMemory => {}
        }
    }
}

/// Lightweight, safe global shortcut manager for `unbezel-app`.
///
/// Supports both channel delivery ([`Self::new`]) and direct callback delivery
/// ([`Self::with_callback`]), and guarantees all OS hotkeys are unregistered cleanly on `Drop`.
pub struct GlobalShortcutManager {
    backend: OsHotkeyBackend,
    callback: GlobalShortcutCallback,
    bindings: HashMap<GlobalShortcutId, GlobalShortcut>,
}

impl fmt::Debug for GlobalShortcutManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlobalShortcutManager")
            .field("backend", &self.backend)
            .field("bindings", &self.bindings)
            .finish_non_exhaustive()
    }
}

impl GlobalShortcutManager {
    /// Creates a new global shortcut manager delivering events over a bounded `mpsc::Receiver`.
    pub fn new() -> (Self, mpsc::Receiver<GlobalShortcutEvent>) {
        let (tx, rx) = mpsc::sync_channel(64);
        let callback: GlobalShortcutCallback = Arc::new(move |event| {
            let _ = tx.try_send(event);
        });
        (Self::with_callback(callback), rx)
    }

    /// Creates a new global shortcut manager invoking `callback` directly whenever a hotkey fires.
    pub fn with_callback(callback: GlobalShortcutCallback) -> Self {
        let backend = OsHotkeyBackend::new(Arc::clone(&callback));
        Self {
            backend,
            callback,
            bindings: HashMap::new(),
        }
    }

    #[cfg(test)]
    fn new_in_memory() -> (Self, mpsc::Receiver<GlobalShortcutEvent>) {
        let (tx, rx) = mpsc::sync_channel(64);
        let callback: GlobalShortcutCallback = Arc::new(move |event| {
            let _ = tx.try_send(event);
        });
        (
            Self {
                backend: OsHotkeyBackend::InMemory,
                callback,
                bindings: HashMap::new(),
            },
            rx,
        )
    }

    /// Registers `shortcut` for `id`, gracefully returning [`ShortcutRegisterOutcome::Unavailable`]
    /// if the shortcut is invalid, duplicates another registered action, or is rejected by the OS.
    pub fn register(
        &mut self,
        id: GlobalShortcutId,
        shortcut: GlobalShortcut,
    ) -> ShortcutRegisterOutcome {
        if let Err(reason) = shortcut.validate() {
            return ShortcutRegisterOutcome::Unavailable(reason.to_owned());
        }
        if let Some((&other_id, _)) = self
            .bindings
            .iter()
            .find(|&(&existing_id, &existing)| existing_id != id && existing == shortcut)
        {
            return ShortcutRegisterOutcome::Unavailable(format!(
                "shortcut already bound to {other_id:?}"
            ));
        }

        if self.bindings.get(&id) == Some(&shortcut) {
            return ShortcutRegisterOutcome::Registered;
        }
        if self.bindings.remove(&id).is_some() {
            self.backend.unregister(id);
        }

        match self.backend.register(id, shortcut) {
            Ok(()) => {
                self.bindings.insert(id, shortcut);
                ShortcutRegisterOutcome::Registered
            }
            Err(reason) => ShortcutRegisterOutcome::Unavailable(reason),
        }
    }

    /// Registers the three default Unbezel workspace shortcuts (`SpaceSwitcher`,
    /// `ToggleWorkspaceMode`, `PullRemoteScreen`) and reports each outcome individually so a
    /// single OS conflict never blocks the remaining shortcuts.
    pub fn register_defaults(&mut self) -> Vec<(GlobalShortcutId, ShortcutRegisterOutcome)> {
        let defaults = [
            GlobalShortcutId::SpaceSwitcher,
            GlobalShortcutId::ToggleWorkspaceMode,
            GlobalShortcutId::PullRemoteScreen,
        ];
        defaults
            .into_iter()
            .map(|id| {
                let outcome = match id.default_shortcut() {
                    Some(shortcut) => self.register(id, shortcut),
                    None => ShortcutRegisterOutcome::Unavailable("no default shortcut".to_owned()),
                };
                (id, outcome)
            })
            .collect()
    }

    /// Unregisters a previously registered shortcut. Returns `true` if it was registered.
    pub fn unregister(&mut self, id: GlobalShortcutId) -> bool {
        if self.bindings.remove(&id).is_some() {
            self.backend.unregister(id);
            true
        } else {
            false
        }
    }

    /// Unregisters every active global shortcut owned by this manager.
    pub fn unregister_all(&mut self) {
        if !self.bindings.is_empty() {
            self.bindings.clear();
            self.backend.unregister_all();
        }
    }

    /// Returns `true` if `id` is currently registered.
    pub fn is_registered(&self, id: GlobalShortcutId) -> bool {
        self.bindings.contains_key(&id)
    }

    /// Returns a snapshot of all currently registered `(id, shortcut)` pairs.
    pub fn registered(&self) -> Vec<(GlobalShortcutId, GlobalShortcut)> {
        self.bindings.iter().map(|(&id, &s)| (id, s)).collect()
    }

    /// Matches an incoming `(modifiers, key)` event against registered bindings—useful when an
    /// active remote-control input hook intercepts keys before the OS hotkey dispatcher.
    pub fn match_shortcut(
        &self,
        modifiers: ShortcutModifiers,
        key: KeyCode,
    ) -> Option<GlobalShortcutId> {
        let candidate = GlobalShortcut::new(modifiers, key);
        self.bindings
            .iter()
            .find_map(|(&id, &shortcut)| (shortcut == candidate).then_some(id))
    }

    /// Matches `(modifiers, key)` and, if registered, emits a [`GlobalShortcutEvent`] through this
    /// manager's channel/callback, returning the triggered [`GlobalShortcutId`].
    pub fn dispatch_if_matched(
        &self,
        modifiers: ShortcutModifiers,
        key: KeyCode,
    ) -> Option<GlobalShortcutId> {
        let id = self.match_shortcut(modifiers, key)?;
        let shortcut = GlobalShortcut::new(modifiers, key);
        (self.callback)(GlobalShortcutEvent {
            id,
            shortcut,
            timestamp_ms: current_timestamp_ms(),
        });
        Some(id)
    }
}

impl Drop for GlobalShortcutManager {
    fn drop(&mut self) {
        self.unregister_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shortcuts_are_valid_and_distinct() {
        let switcher = GlobalShortcutId::SpaceSwitcher.default_shortcut().unwrap();
        let mode = GlobalShortcutId::ToggleWorkspaceMode
            .default_shortcut()
            .unwrap();
        let pull = GlobalShortcutId::PullRemoteScreen
            .default_shortcut()
            .unwrap();

        assert!(switcher.validate().is_ok());
        assert!(mode.validate().is_ok());
        assert!(pull.validate().is_ok());
        assert_ne!(switcher, mode);
        assert_ne!(mode, pull);
        assert_ne!(switcher, pull);
        assert_eq!(switcher.key, KeyCode::Space);
        assert!(switcher.modifiers.alt);
    }

    #[test]
    fn validation_rejects_unmodified_printable_and_modifier_only_keys() {
        assert!(
            GlobalShortcut::new(ShortcutModifiers::NONE, KeyCode::KeyA)
                .validate()
                .is_err()
        );
        assert!(
            GlobalShortcut::new(ShortcutModifiers::ALT, KeyCode::ShiftLeft)
                .validate()
                .is_err()
        );
        assert!(
            GlobalShortcut::new(ShortcutModifiers::NONE, KeyCode::F12)
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn manager_registers_detects_duplicates_dispatches_and_unregisters() {
        let (mut mgr, rx) = GlobalShortcutManager::new_in_memory();
        let outcomes = mgr.register_defaults();
        assert_eq!(outcomes.len(), 3);
        assert!(outcomes.iter().all(|(_, o)| o.is_registered()));
        assert_eq!(mgr.registered().len(), 3);

        // Duplicate binding for another action degrades gracefully to Unavailable.
        let dup = mgr.register(
            GlobalShortcutId::Custom(99),
            GlobalShortcutId::SpaceSwitcher.default_shortcut().unwrap(),
        );
        assert!(!dup.is_registered());

        // Matching & dispatching delivers event over the channel.
        let triggered = mgr.dispatch_if_matched(ShortcutModifiers::ALT, KeyCode::Space);
        assert_eq!(triggered, Some(GlobalShortcutId::SpaceSwitcher));
        let ev = rx.try_recv().expect("shortcut event must be emitted");
        assert_eq!(ev.id, GlobalShortcutId::SpaceSwitcher);
        assert_eq!(ev.shortcut.key, KeyCode::Space);

        // Unregister removes binding cleanly.
        assert!(mgr.unregister(GlobalShortcutId::SpaceSwitcher));
        assert!(!mgr.is_registered(GlobalShortcutId::SpaceSwitcher));
        assert!(
            mgr.dispatch_if_matched(ShortcutModifiers::ALT, KeyCode::Space)
                .is_none()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_native_global_shortcut_lifecycle_is_safe_and_reversible() {
        let (mut mgr, _rx) = GlobalShortcutManager::new();
        // Use an uncommon binding so we don't collide with user shortcuts during tests.
        let binding = GlobalShortcut::new(
            ShortcutModifiers {
                ctrl: true,
                alt: true,
                shift: true,
                meta: true,
            },
            KeyCode::F12,
        );
        let outcome = mgr.register(GlobalShortcutId::Custom(777), binding);
        // HIToolbox / Carbon hotkey registration is strictly dispatched onto the macOS main
        // queue: on the main thread (e.g. `--test-threads=1`) it registers immediately; on a
        // headless cargo-test worker thread without a running AppKit main runloop it times out
        // cleanly without ever calling HIToolbox off-thread or deadlocking.
        match outcome {
            ShortcutRegisterOutcome::Registered => {
                assert!(mgr.is_registered(GlobalShortcutId::Custom(777)));
                assert!(mgr.unregister(GlobalShortcutId::Custom(777)));
                assert!(!mgr.is_registered(GlobalShortcutId::Custom(777)));
            }
            ShortcutRegisterOutcome::Unavailable(reason) => {
                assert!(
                    reason.contains("-1712"),
                    "unexpected off-main-thread Carbon hotkey outcome: {reason}"
                );
                assert!(!mgr.is_registered(GlobalShortcutId::Custom(777)));
            }
        }
    }
}
