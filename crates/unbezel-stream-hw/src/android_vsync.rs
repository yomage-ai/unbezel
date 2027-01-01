//! Android NDK `AChoreographer` 60/120 Hz hardware `VSync` bridge (`minSdk = 26`).
//!
//! - Uses `dlsym` runtime loading for API 29+ `AChoreographer_postFrameCallback64` (`i64` ns
//!   timestamps without 32-bit overflow).
//! - Gracefully falls back to API 24-28 `AChoreographer_postFrameCallback` (`c_long` ns) when
//!   running on Android 8.0-9.0 devices.
//! - Feeds hardware `VBlank` timestamps into [`VsyncClockBridge`] for closed-loop 120 Hz `VsyncPll`.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::HwResult;
use crate::mobile::VsyncClockBridge;
use crate::types::VsyncSample;

#[allow(unsafe_code)]
mod ffi {
    use std::ffi::{c_char, c_long, c_void};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use crate::mobile::VsyncClockBridge;

    const RTLD_DEFAULT: *mut c_void = ptr::null_mut();

    #[repr(C)]
    pub(super) struct AChoreographer {
        _private: [u8; 0],
    }

    type FrameCallback32 = extern "C" fn(c_long, *mut c_void);
    type FrameCallback64 = extern "C" fn(i64, *mut c_void);
    type PostFrameCallback64Fn =
        unsafe extern "C" fn(*mut AChoreographer, FrameCallback64, *mut c_void);

    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn AChoreographer_getInstance() -> *mut AChoreographer;
        fn AChoreographer_postFrameCallback(
            choreographer: *mut AChoreographer,
            callback: FrameCallback32,
            data: *mut c_void,
        );
    }

    pub(super) struct CallbackState {
        pub bridge: Arc<VsyncClockBridge>,
        pub active: AtomicBool,
        pub armed: AtomicBool,
        pub last_frame_ns: AtomicU64,
        pub post64: Option<PostFrameCallback64Fn>,
    }

    fn record_vblank_ns(state: &CallbackState, frame_time_ns: u64) {
        let prev = state.last_frame_ns.swap(frame_time_ns, Ordering::AcqRel);
        let delta_ns = if prev != 0 && frame_time_ns > prev {
            frame_time_ns - prev
        } else {
            16_666_667
        };
        let period_us = (delta_ns / 1_000).clamp(4_167, 41_667);
        // `frameTimeNanos` is the timestamp of the VSync that just fired, so next VBlank is ~1 period ahead.
        state.bridge.report_vblank_delta(period_us, period_us);
    }

    extern "C" fn on_choreographer_frame64(frame_time_nanos: i64, data: *mut c_void) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if data.is_null() {
                return;
            }
            // SAFETY: `data` is a leaked `Arc::into_raw` reference released after callback returns.
            let state = unsafe { Arc::from_raw(data.cast::<CallbackState>()) };
            state.armed.store(false, Ordering::Release);
            if !state.active.load(Ordering::Acquire) {
                return;
            }
            record_vblank_ns(&state, frame_time_nanos.max(0) as u64);
            // Re-arm for continuous VSync ticks on the looper thread.
            post_next(&state);
        }));
    }

    extern "C" fn on_choreographer_frame32(frame_time_nanos: c_long, data: *mut c_void) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if data.is_null() {
                return;
            }
            // SAFETY: `data` is a leaked `Arc::into_raw` reference released after callback returns.
            let state = unsafe { Arc::from_raw(data.cast::<CallbackState>()) };
            state.armed.store(false, Ordering::Release);
            if !state.active.load(Ordering::Acquire) {
                return;
            }
            record_vblank_ns(&state, frame_time_nanos.max(0) as u64);
            post_next(&state);
        }));
    }

    pub(super) fn probe_post_frame_callback64() -> Option<PostFrameCallback64Fn> {
        // SAFETY: `dlsym` lookup for API 29+ symbol on `libandroid.so`.
        let sym = unsafe { dlsym(RTLD_DEFAULT, c"AChoreographer_postFrameCallback64".as_ptr()) };
        if sym.is_null() {
            None
        } else {
            // SAFETY: Signature matches Android NDK `<android/choreographer.h>`.
            Some(unsafe { std::mem::transmute::<*mut c_void, PostFrameCallback64Fn>(sym) })
        }
    }

    pub(super) fn post_next(state: &Arc<CallbackState>) -> bool {
        if !state.active.load(Ordering::Acquire) {
            return false;
        }
        // SAFETY: Returns thread-local `AChoreographer*` (NULL if current thread has no ALooper).
        let ch = unsafe { AChoreographer_getInstance() };
        if ch.is_null() {
            return false;
        }
        if state
            .armed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return true;
        }
        let raw = Arc::into_raw(Arc::clone(state)).cast_mut().cast::<c_void>();
        // SAFETY: `ch` is non-null on this looper thread and callback consumes the `Arc::into_raw`.
        unsafe {
            if let Some(post64) = state.post64 {
                post64(ch, on_choreographer_frame64, raw);
            } else {
                AChoreographer_postFrameCallback(ch, on_choreographer_frame32, raw);
            }
        }
        true
    }
}

/// Android `AChoreographer` `VSync` driver feeding 60/120 Hz `VBlank` timestamps into [`VsyncClockBridge`].
pub struct AndroidChoreographerVsync {
    state: Arc<ffi::CallbackState>,
}

impl fmt::Debug for AndroidChoreographerVsync {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AndroidChoreographerVsync")
            .field("uses_api29_64bit", &self.state.post64.is_some())
            .field("active", &self.state.active.load(Ordering::Relaxed))
            .field("armed", &self.state.armed.load(Ordering::Relaxed))
            .finish()
    }
}

impl Drop for AndroidChoreographerVsync {
    fn drop(&mut self) {
        self.state.active.store(false, Ordering::Release);
    }
}

impl AndroidChoreographerVsync {
    /// Creates an Android `AChoreographer` `VSync` driver attached to `bridge`.
    ///
    /// Automatically uses `AChoreographer_postFrameCallback64` on API 29+ and falls back to
    /// `AChoreographer_postFrameCallback` on API 26-28. If constructed on a thread with an
    /// active `ALooper`, immediately arms the first callback.
    pub fn new(bridge: Arc<VsyncClockBridge>) -> HwResult<Self> {
        let state = Arc::new(ffi::CallbackState {
            bridge,
            active: AtomicBool::new(true),
            armed: AtomicBool::new(false),
            last_frame_ns: std::sync::atomic::AtomicU64::new(0),
            post64: ffi::probe_post_frame_callback64(),
        });
        let _ = ffi::post_next(&state);
        Ok(Self { state })
    }

    /// Returns `true` when API 29+ 64-bit `AChoreographer_postFrameCallback64` is active.
    pub fn uses_64bit_choreographer(&self) -> bool {
        self.state.post64.is_some()
    }

    /// Arms the next choreographer `VSync` callback if called on an Android `ALooper` thread and
    /// not already armed.
    pub fn request_next_if_attached(&self) -> bool {
        ffi::post_next(&self.state)
    }

    /// Predicts the next hardware `VBlank` from the underlying [`VsyncClockBridge`].
    pub fn predict_next_vblank_us(&self) -> VsyncSample {
        self.state.bridge.predict_next_vblank_us()
    }
}
