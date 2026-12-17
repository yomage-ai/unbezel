use serde::{Deserialize, Serialize};

use crate::device::DeviceId;

/// Screen boundary edge used for physical adjacency and crossing detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }

    pub const fn is_horizontal_crossing(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }
}

/// Why attention/focus moved to the current target device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FocusReason {
    Initial,
    EdgeCross(Edge),
    ExplicitCommand,
    EmergencyEscape,
    PeerDisconnected,
    HeartbeatTimeout,
}

/// First-class global attention state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusState {
    /// Device currently receiving user input and attention-routed notifications.
    pub active_device: DeviceId,
    /// Device physically capturing the keyboard/mouse hardware.
    pub owner_device: DeviceId,
    /// Monotonic focus transition counter.
    pub generation: u64,
    /// Cause of the most recent focus transition.
    pub reason: FocusReason,
    /// Foreground application name on the active device (used for per-app keymap exceptions).
    pub foreground_app: Option<String>,
}

impl FocusState {
    pub fn initial(local_device: DeviceId) -> Self {
        Self {
            active_device: local_device.clone(),
            owner_device: local_device,
            generation: 0,
            reason: FocusReason::Initial,
            foreground_app: None,
        }
    }

    pub fn is_remote(&self) -> bool {
        self.active_device != self.owner_device
    }
}
