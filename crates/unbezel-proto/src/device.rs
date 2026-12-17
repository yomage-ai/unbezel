use std::{fmt, sync::Arc};

use serde::{Deserialize, Serialize};

/// Stable peer identifier backed by `Arc<str>` so cloning on input hot paths
/// performs zero heap allocations.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DeviceId(pub Arc<str>);

impl DeviceId {
    pub fn new(id: impl Into<Arc<str>>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for DeviceId {
    fn from(value: &str) -> Self {
        Self(Arc::from(value))
    }
}

impl From<String> for DeviceId {
    fn from(value: String) -> Self {
        Self(Arc::from(value))
    }
}

/// Operating system class of a peer device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Platform {
    Windows,
    MacOs,
    Linux,
    Android,
    Ios,
}

impl Platform {
    /// Returns true if the platform uses `Meta` (`Cmd`) as its primary shortcut modifier.
    pub const fn uses_meta_as_primary_shortcut(self) -> bool {
        matches!(self, Self::MacOs | Self::Ios)
    }
}

/// Spatial role a device plays on the desk canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeviceRole {
    /// Independent system adjacent to screen edges; participates in mouse/keyboard crossing.
    Control,
    /// Borrowed as an extended virtual display for another host.
    Display,
    /// Floating interactive mirror window (e.g. phone or headless mini-PC).
    Portal,
    /// Quick-transfer pocket node; never entered by accidental mouse edge crossing.
    Pocket,
}

impl DeviceRole {
    /// Only `Control` devices participate in seamless pointer edge crossing.
    pub const fn accepts_edge_crossing(self) -> bool {
        matches!(self, Self::Control)
    }
}

/// Logical resolution, scale, and physical dimensions (in millimeters) of a display.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DisplaySpec {
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub physical_width_mm: f32,
    pub physical_height_mm: f32,
    pub scale_factor: f32,
}

impl DisplaySpec {
    /// Constructs a [`DisplaySpec`] from diagonal screen size in inches and pixel aspect ratio.
    pub fn from_diagonal_inches(
        pixel_width: u32,
        pixel_height: u32,
        diagonal_inches: f32,
        scale_factor: f32,
    ) -> Self {
        let w = pixel_width.max(1) as f32;
        let h = pixel_height.max(1) as f32;
        let diag_px = w.hypot(h);
        let diag_mm = diagonal_inches.max(1.0) * 25.4;
        let physical_width_mm = diag_mm * (w / diag_px);
        let physical_height_mm = diag_mm * (h / diag_px);
        Self {
            pixel_width,
            pixel_height,
            physical_width_mm,
            physical_height_mm,
            scale_factor: scale_factor.max(0.5),
        }
    }

    pub fn is_valid(&self) -> bool {
        self.pixel_width > 0
            && self.pixel_height > 0
            && self.physical_width_mm.is_finite()
            && self.physical_height_mm.is_finite()
            && self.physical_width_mm > 0.0
            && self.physical_height_mm > 0.0
            && self.scale_factor.is_finite()
            && self.scale_factor > 0.0
    }

    /// Pixels per millimeter along the X axis.
    pub fn px_per_mm_x(&self) -> f32 {
        self.pixel_width as f32 / self.physical_width_mm
    }

    /// Pixels per millimeter along the Y axis.
    pub fn px_per_mm_y(&self) -> f32 {
        self.pixel_height as f32 / self.physical_height_mm
    }
}

/// Hardware/OS capabilities advertised by a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DeviceCapabilities {
    pub input_capture: bool,
    pub input_inject: bool,
    pub clipboard: bool,
    pub edge_shelf: bool,
    pub audio_capture: bool,
    pub audio_render: bool,
    pub display_sink: bool,
}

impl DeviceCapabilities {
    pub const fn desktop_full() -> Self {
        Self {
            input_capture: true,
            input_inject: true,
            clipboard: true,
            edge_shelf: true,
            audio_capture: true,
            audio_render: true,
            display_sink: true,
        }
    }

    pub const fn mobile_pocket() -> Self {
        Self {
            input_capture: false,
            input_inject: false,
            clipboard: true,
            edge_shelf: true,
            audio_capture: true,
            audio_render: true,
            display_sink: false,
        }
    }
}

/// First-class spatial device descriptor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: DeviceId,
    pub name: String,
    pub platform: Platform,
    pub role: DeviceRole,
    pub display: DisplaySpec,
    pub capabilities: DeviceCapabilities,
}

impl DeviceInfo {
    pub fn new(
        id: DeviceId,
        name: impl Into<String>,
        platform: Platform,
        role: DeviceRole,
        display: DisplaySpec,
        capabilities: DeviceCapabilities,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            platform,
            role,
            display,
            capabilities,
        }
    }
}
