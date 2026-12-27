use serde::{Deserialize, Serialize};

use crate::{
    device::DeviceInfo,
    focus::FocusState,
    input::{KeyCode, MouseButton},
    payload::PayloadOffer,
};

/// Logical pixel rectangle on a peer display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Encoded image format used for remote screen captures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ImageFormat {
    #[default]
    Png,
}

/// Request asking a local or remote peer to capture its display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenCaptureRequest {
    pub request_id: u64,
    pub region: Option<ScreenRegion>,
    pub max_width: Option<u32>,
    pub format: ImageFormat,
}

/// Captured display image and its logical coordinate mapping metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapturedScreen {
    pub request_id: u64,
    pub width: u32,
    pub height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale_factor: f32,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// High-level pointer action executed by an authorized local/remote agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentPointerAction {
    Move {
        x_px: f32,
        y_px: f32,
    },
    Click {
        x_px: f32,
        y_px: f32,
        button: MouseButton,
        count: u8,
    },
    Drag {
        from_x_px: f32,
        from_y_px: f32,
        to_x_px: f32,
        to_y_px: f32,
        button: MouseButton,
        steps: u8,
    },
    Scroll {
        x_px: Option<f32>,
        y_px: Option<f32>,
        dx: f32,
        dy: f32,
    },
}

/// High-level keyboard action executed by an authorized local/remote agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentKeyboardAction {
    TypeText {
        text: String,
    },
    Press {
        code: KeyCode,
    },
    Hotkey {
        modifiers: Vec<KeyCode>,
        key: KeyCode,
    },
    ReleaseAll,
}

/// Scroll direction for semantic UI node scrolling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiScrollDirection {
    Forward,
    Backward,
}

/// System-level device global actions (primarily for Android Accessibility / Enhanced Mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceGlobalAction {
    Back,
    Home,
    Recents,
    Notifications,
    QuickSettings,
    LockScreen,
    PowerDialog,
    WakeScreen,
}

/// Semantic UI / device automation action (Default Accessibility Mode + built-in Enhanced Mode fallback).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentUiAction {
    ClickNode {
        view_id: Option<String>,
        text: Option<String>,
        content_desc: Option<String>,
        #[serde(default)]
        index: u32,
    },
    SetText {
        view_id: Option<String>,
        text: Option<String>,
        content_desc: Option<String>,
        value: String,
        #[serde(default)]
        index: u32,
    },
    ScrollNode {
        view_id: Option<String>,
        text: Option<String>,
        content_desc: Option<String>,
        direction: UiScrollDirection,
        #[serde(default)]
        index: u32,
    },
    GlobalAction {
        action: DeviceGlobalAction,
    },
    OpenApp {
        package: String,
    },
    OpenUrl {
        url: String,
    },
    Pinch {
        center_x_px: f32,
        center_y_px: f32,
        start_distance_px: f32,
        end_distance_px: f32,
        #[serde(default = "default_pinch_duration_ms")]
        duration_ms: u32,
    },
}

const fn default_pinch_duration_ms() -> u32 {
    300
}

/// Request asking a remote peer to inspect its active UI accessibility tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiTreeRequest {
    pub request_id: u64,
    pub max_depth: Option<u16>,
    #[serde(default)]
    pub include_invisible: bool,
}

/// Single semantic UI node in an accessibility hierarchy snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiNode {
    pub id: u32,
    pub class_name: String,
    #[serde(default)]
    pub package_name: Option<String>,
    #[serde(default)]
    pub view_id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub content_desc: Option<String>,
    /// Screen bounds in physical pixels `[left, top, right, bottom]`.
    pub bounds: [i32; 4],
    #[serde(default)]
    pub clickable: bool,
    #[serde(default)]
    pub editable: bool,
    #[serde(default)]
    pub scrollable: bool,
    #[serde(default)]
    pub checkable: bool,
    #[serde(default)]
    pub checked: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub selected: bool,
    #[serde(default)]
    pub visible: bool,
    #[serde(default)]
    pub children: Vec<UiNode>,
}

/// UI accessibility tree snapshot returned by [`UiTreeRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiTreeResponse {
    pub request_id: u64,
    pub ok: bool,
    #[serde(default)]
    pub foreground_package: Option<String>,
    pub display_width: u32,
    pub display_height: u32,
    #[serde(default)]
    pub nodes: Vec<UiNode>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Unified remote/local automation action dispatched over the control lane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentAction {
    Pointer(AgentPointerAction),
    Keyboard(AgentKeyboardAction),
    ClipboardRead {
        mime_type: String,
    },
    ClipboardWrite {
        mime_type: String,
        bytes: Vec<u8>,
    },
    /// Appended semantic UI / device action (node click/text/scroll, global keys, app launch, pinch).
    UiAction(AgentUiAction),
}

/// Completion result for an [`AgentAction`] request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentActionResponse {
    pub request_id: u64,
    pub ok: bool,
    pub error: Option<String>,
    pub clipboard_bytes: Option<Vec<u8>>,
}

/// Point-in-time state snapshot for deterministic assertions and AI observation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentStateSnapshot {
    pub device: DeviceInfo,
    pub focus: FocusState,
    pub cursor_x_px: f32,
    pub cursor_y_px: f32,
    pub held_keys: Vec<KeyCode>,
    pub held_buttons: Vec<MouseButton>,
    pub agent_enabled: bool,
    pub last_clipboard_offer: Option<PayloadOffer>,
    pub shelf_count: usize,
}
