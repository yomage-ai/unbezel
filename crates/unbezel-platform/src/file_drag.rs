//! Copy-only drag source driven either by a remote control connection or by
//! the physical mouse after dragging out of a viewer.
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use crate::{PlatformError, PrepareDroppedFile};

#[derive(Clone, Debug, Default)]
pub struct DragControl(Arc<AtomicU8>);

impl DragControl {
    pub fn release(&self) {
        let _ = self
            .0
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
    }

    pub fn cancel(&self) {
        self.0.store(2, Ordering::Release);
    }

    pub fn released(&self) -> bool {
        self.0.load(Ordering::Acquire) == 1
    }

    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == 2
    }
}

pub(crate) fn read_drag() -> Vec<PathBuf> {
    if crate::os_outbound_drag_active() {
        return Vec::new();
    }
    #[cfg(target_os = "macos")]
    return crate::mac::read_drag();
    #[cfg(windows)]
    return crate::win::drag::read_drag();
    #[cfg(not(any(target_os = "macos", windows)))]
    Vec::new()
}

#[cfg_attr(not(target_os = "macos"), allow(clippy::needless_pass_by_value))] // AppKit owns these until main-queue dispatch.
pub(crate) fn start(
    entries: Vec<(PathBuf, bool)>,
    prepare: PrepareDroppedFile,
    control: DragControl,
    local_mouse: bool,
) -> Result<(), PlatformError> {
    #[cfg(target_os = "macos")]
    return crate::mac::start_peer_drag(entries, prepare, control, local_mouse);
    #[cfg(windows)]
    return crate::win::drag::start_peer_drag(&entries, &prepare, control, local_mouse);
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (entries, prepare, control, local_mouse);
        Err(PlatformError::Unsupported("本平台不支持跨屏拖放".into()))
    }
}
