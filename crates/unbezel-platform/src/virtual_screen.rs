//! A local extended display presented on the adjacent real panel. The OS keeps
//! the cursor, keyboard focus, window dragging and hit testing on their real
//! desktop coordinates. A mirror must never acquire a remote control lease.
#[cfg(target_os = "macos")]
#[path = "virtual_screen/mac.rs"]
mod native;
#[cfg(windows)]
#[path = "virtual_screen/windows/mod.rs"]
mod native;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    #[default]
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Starting,
    Ready,
    Failed(String),
}

/// Only the owner may stop a session. Never restore the desktop by changing
/// which device has the network focus, or start from a saved preference.
#[derive(Debug)]
pub struct VirtualScreen {
    #[cfg(any(windows, target_os = "macos"))]
    inner: native::Session,
}

impl VirtualScreen {
    /// Call on the main thread of the desktop application.
    pub fn start(side: Side) -> Result<Self, String> {
        #[cfg(windows)]
        return Self::start_with_diagnostics(side, |_| {});
        #[cfg(target_os = "macos")]
        {
            native::Session::start(side).map(|inner| Self { inner })
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = side;
            Err("此平台暂不支持虚拟屏幕".into())
        }
    }

    /// The worker reports fixed event names, never window titles or input data.
    #[cfg(windows)]
    pub fn start_with_diagnostics(
        side: Side,
        report: impl Fn(&'static str) + Send + 'static,
    ) -> Result<Self, String> {
        native::Session::start(side, report).map(|inner| Self { inner })
    }

    pub fn status(&self) -> Status {
        #[cfg(any(windows, target_os = "macos"))]
        {
            self.inner.status()
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        Status::Failed("此平台暂不支持虚拟屏幕".into())
    }

    /// Explicit close lets the GUI report a failure to restore the desktop.
    pub fn stop(self) -> Result<(), String> {
        #[cfg(windows)]
        {
            let mut session = self.inner;
            session.shutdown()
        }
        #[cfg(not(windows))]
        Ok(())
    }
}

#[cfg(windows)]
pub use native::run_screen_worker;
