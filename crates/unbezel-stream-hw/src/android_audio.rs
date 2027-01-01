//! Android NDK `libaaudio.so` (`AAudio`) ultra-low-latency 48 kHz stereo audio output sink
//! (`minSdk = 26`).
//!
//! - Uses `AAUDIO_PERFORMANCE_MODE_LOW_LATENCY` with a lock-free wait-free [`AudioSpscRing`]
//!   (automatic 45 ms backlog trimming, zero mutexes or allocations in the RT callback).
//! - All C callbacks wrap `std::panic::catch_unwind`.
//! - Sets [`AndroidAudioRenderSink::needs_fallback`] if the `AAudio` stream disconnects or hits an
//!   OEM driver error so the Android host can smoothly recreate or fall back to `AudioTrack`.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::{HwError, HwResult};
use crate::mobile::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_HZ, AudioSpscRing};
use crate::traits::AudioRenderSink;

#[allow(unsafe_code, clippy::cast_possible_wrap)]
mod ffi {
    use std::ffi::c_void;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr::{self, NonNull};
    use std::slice;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::error::{HwError, HwResult};
    use crate::mobile::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_HZ, AudioSpscRing};

    const AAUDIO_OK: i32 = 0;
    const AAUDIO_DIRECTION_OUTPUT: i32 = 0;
    const AAUDIO_FORMAT_PCM_I16: i32 = 1;
    const AAUDIO_SHARING_MODE_SHARED: i32 = 1;
    const AAUDIO_PERFORMANCE_MODE_LOW_LATENCY: i32 = 12;
    const AAUDIO_CALLBACK_RESULT_CONTINUE: i32 = 0;
    const AAUDIO_CALLBACK_RESULT_STOP: i32 = 1;

    #[repr(C)]
    struct AAudioStreamBuilder {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct AAudioStream {
        _private: [u8; 0],
    }

    type DataCallbackFn = extern "C" fn(*mut AAudioStream, *mut c_void, *mut c_void, i32) -> i32;
    type ErrorCallbackFn = extern "C" fn(*mut AAudioStream, *mut c_void, i32);

    unsafe extern "C" {
        fn AAudio_createStreamBuilder(builder: *mut *mut AAudioStreamBuilder) -> i32;
        fn AAudioStreamBuilder_delete(builder: *mut AAudioStreamBuilder) -> i32;
        fn AAudioStreamBuilder_setDirection(builder: *mut AAudioStreamBuilder, direction: i32);
        fn AAudioStreamBuilder_setSampleRate(builder: *mut AAudioStreamBuilder, sample_rate: i32);
        fn AAudioStreamBuilder_setChannelCount(
            builder: *mut AAudioStreamBuilder,
            channel_count: i32,
        );
        fn AAudioStreamBuilder_setFormat(builder: *mut AAudioStreamBuilder, format: i32);
        fn AAudioStreamBuilder_setSharingMode(builder: *mut AAudioStreamBuilder, sharing_mode: i32);
        fn AAudioStreamBuilder_setPerformanceMode(builder: *mut AAudioStreamBuilder, mode: i32);
        fn AAudioStreamBuilder_setDataCallback(
            builder: *mut AAudioStreamBuilder,
            callback: DataCallbackFn,
            user_data: *mut c_void,
        );
        fn AAudioStreamBuilder_setErrorCallback(
            builder: *mut AAudioStreamBuilder,
            callback: ErrorCallbackFn,
            user_data: *mut c_void,
        );
        fn AAudioStreamBuilder_openStream(
            builder: *mut AAudioStreamBuilder,
            stream: *mut *mut AAudioStream,
        ) -> i32;
        fn AAudioStream_requestStart(stream: *mut AAudioStream) -> i32;
        fn AAudioStream_requestStop(stream: *mut AAudioStream) -> i32;
        fn AAudioStream_close(stream: *mut AAudioStream) -> i32;
    }

    struct CallbackContext {
        ring: Arc<AudioSpscRing>,
        stopped: Arc<AtomicBool>,
        needs_fallback: Arc<AtomicBool>,
    }

    extern "C" fn aaudio_data_callback(
        _stream: *mut AAudioStream,
        user_data: *mut c_void,
        audio_data: *mut c_void,
        num_frames: i32,
    ) -> i32 {
        let res = catch_unwind(AssertUnwindSafe(|| {
            if user_data.is_null() || audio_data.is_null() || num_frames <= 0 {
                return AAUDIO_CALLBACK_RESULT_CONTINUE;
            }
            // SAFETY: `user_data` points to live `CallbackContext` owned by `AAudioStreamHandle`
            // until after `AAudioStream_close` returns.
            let ctx = unsafe { &*(user_data.cast::<CallbackContext>()) };
            if ctx.stopped.load(Ordering::Acquire) {
                return AAUDIO_CALLBACK_RESULT_STOP;
            }
            let total_samples = (num_frames as usize).saturating_mul(AUDIO_CHANNELS);
            // SAFETY: `audio_data` is writable for `num_frames * 2` `i16` samples.
            let dst = unsafe { slice::from_raw_parts_mut(audio_data.cast::<i16>(), total_samples) };
            let _ = ctx.ring.pop_pcm(dst);
            AAUDIO_CALLBACK_RESULT_CONTINUE
        }));
        res.unwrap_or(AAUDIO_CALLBACK_RESULT_STOP)
    }

    extern "C" fn aaudio_error_callback(
        _stream: *mut AAudioStream,
        user_data: *mut c_void,
        _error: i32,
    ) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if user_data.is_null() {
                return;
            }
            // SAFETY: `user_data` points to live `CallbackContext` until `AAudioStream_close`.
            let ctx = unsafe { &*(user_data.cast::<CallbackContext>()) };
            ctx.needs_fallback.store(true, Ordering::Release);
        }));
    }

    pub(super) struct AAudioStreamHandle {
        stream: NonNull<AAudioStream>,
        ctx_ptr: *mut CallbackContext,
        stopped: Arc<AtomicBool>,
    }

    // SAFETY: Owned exclusively by `AndroidAudioRenderSink` and closed before `ctx_ptr` is freed.
    unsafe impl Send for AAudioStreamHandle {}

    impl Drop for AAudioStreamHandle {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Release);
            // SAFETY: `AAudioStream_close` synchronizes and joins callbacks before returning,
            // after which reclaiming `ctx_ptr` via `Box::from_raw` is guaranteed free of races.
            unsafe {
                let _ = AAudioStream_requestStop(self.stream.as_ptr());
                let _ = AAudioStream_close(self.stream.as_ptr());
                if !self.ctx_ptr.is_null() {
                    drop(Box::from_raw(self.ctx_ptr));
                    self.ctx_ptr = ptr::null_mut();
                }
            }
        }
    }

    impl AAudioStreamHandle {
        pub(super) fn create_and_start(
            ring: Arc<AudioSpscRing>,
            needs_fallback: Arc<AtomicBool>,
        ) -> HwResult<Self> {
            let mut builder: *mut AAudioStreamBuilder = ptr::null_mut();
            // SAFETY: Allocate AAudio stream builder.
            let st = unsafe { AAudio_createStreamBuilder(&raw mut builder) };
            if st != AAUDIO_OK || builder.is_null() {
                return Err(HwError::Backend {
                    code: st,
                    message: format!("AAudio_createStreamBuilder failed (code={st})"),
                });
            }

            let stopped = Arc::new(AtomicBool::new(false));
            let ctx = Box::new(CallbackContext {
                ring,
                stopped: Arc::clone(&stopped),
                needs_fallback,
            });
            let ctx_ptr = Box::into_raw(ctx);

            // SAFETY: Configure 48 kHz stereo Int16 low-latency output stream.
            unsafe {
                AAudioStreamBuilder_setDirection(builder, AAUDIO_DIRECTION_OUTPUT);
                AAudioStreamBuilder_setSampleRate(builder, AUDIO_SAMPLE_RATE_HZ as i32);
                AAudioStreamBuilder_setChannelCount(builder, AUDIO_CHANNELS as i32);
                AAudioStreamBuilder_setFormat(builder, AAUDIO_FORMAT_PCM_I16);
                AAudioStreamBuilder_setSharingMode(builder, AAUDIO_SHARING_MODE_SHARED);
                AAudioStreamBuilder_setPerformanceMode(
                    builder,
                    AAUDIO_PERFORMANCE_MODE_LOW_LATENCY,
                );
                AAudioStreamBuilder_setDataCallback(builder, aaudio_data_callback, ctx_ptr.cast());
                AAudioStreamBuilder_setErrorCallback(
                    builder,
                    aaudio_error_callback,
                    ctx_ptr.cast(),
                );
            }

            let mut raw_stream: *mut AAudioStream = ptr::null_mut();
            // SAFETY: Open stream and delete builder.
            let open_st = unsafe { AAudioStreamBuilder_openStream(builder, &raw mut raw_stream) };
            unsafe {
                let _ = AAudioStreamBuilder_delete(builder);
            }
            let Some(stream) = NonNull::new(raw_stream).filter(|_| open_st == AAUDIO_OK) else {
                // SAFETY: Stream never opened; reclaim `ctx_ptr`.
                unsafe { drop(Box::from_raw(ctx_ptr)) };
                return Err(HwError::Backend {
                    code: open_st,
                    message: format!("AAudioStreamBuilder_openStream failed (code={open_st})"),
                });
            };

            // SAFETY: Start audio playback callbacks.
            let start_st = unsafe { AAudioStream_requestStart(stream.as_ptr()) };
            if start_st != AAUDIO_OK {
                // SAFETY: Close stream cleanly before dropping `ctx_ptr`.
                unsafe {
                    let _ = AAudioStream_close(stream.as_ptr());
                    drop(Box::from_raw(ctx_ptr));
                }
                return Err(HwError::Backend {
                    code: start_st,
                    message: format!("AAudioStream_requestStart failed (code={start_st})"),
                });
            }

            Ok(Self {
                stream,
                ctx_ptr,
                stopped,
            })
        }
    }
}

/// Low-latency native Android `AAudio` 48 kHz stereo audio output sink implementing [`AudioRenderSink`].
pub struct AndroidAudioRenderSink {
    ring: Arc<AudioSpscRing>,
    needs_fallback: Arc<AtomicBool>,
    stream: Option<ffi::AAudioStreamHandle>,
}

impl fmt::Debug for AndroidAudioRenderSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AndroidAudioRenderSink")
            .field("running", &self.stream.is_some())
            .field("muted", &self.ring.is_muted())
            .field("needs_fallback", &self.needs_fallback())
            .finish_non_exhaustive()
    }
}

impl Default for AndroidAudioRenderSink {
    fn default() -> Self {
        Self::new()
    }
}

impl AndroidAudioRenderSink {
    /// Creates an idle Android `AAudio` low-latency audio sink.
    pub fn new() -> Self {
        Self {
            ring: Arc::new(AudioSpscRing::new()),
            needs_fallback: Arc::new(AtomicBool::new(false)),
            stream: None,
        }
    }

    /// Returns `true` when `AAudio` encountered a disconnect or OEM driver error and the host
    /// should either restart the sink or fall back to Android `AudioTrack`.
    pub fn needs_fallback(&self) -> bool {
        self.needs_fallback.load(Ordering::Acquire)
    }

    /// Returns a shared handle to the underlying lock-free 48 kHz stereo [`AudioSpscRing`] so a
    /// Kotlin `AudioTrack` fallback can drain the exact same ring if needed.
    pub fn ring(&self) -> Arc<AudioSpscRing> {
        Arc::clone(&self.ring)
    }
}

impl AudioRenderSink for AndroidAudioRenderSink {
    fn start(&mut self) -> HwResult<()> {
        if self.stream.is_some() && !self.needs_fallback() {
            return Ok(());
        }
        self.stream.take();
        self.needs_fallback.store(false, Ordering::Release);
        match ffi::AAudioStreamHandle::create_and_start(
            Arc::clone(&self.ring),
            Arc::clone(&self.needs_fallback),
        ) {
            Ok(h) => {
                self.stream = Some(h);
                Ok(())
            }
            Err(e) => {
                self.needs_fallback.store(true, Ordering::Release);
                Err(e)
            }
        }
    }

    fn stop(&mut self) -> HwResult<()> {
        self.stream.take();
        self.ring.reset_consumer();
        Ok(())
    }

    fn write_pcm(&mut self, pcm_i16: &[i16], channels: u8, sample_rate_hz: u32) -> HwResult<()> {
        if usize::from(channels) != AUDIO_CHANNELS
            || sample_rate_hz != AUDIO_SAMPLE_RATE_HZ
            || self.ring.is_muted()
        {
            return Ok(());
        }
        if self.needs_fallback() {
            return Err(HwError::Backend {
                code: -899,
                message: "AAudio stream disconnected; recreate or fall back to AudioTrack"
                    .to_owned(),
            });
        }
        let _ = self.ring.push_pcm(pcm_i16);
        Ok(())
    }

    fn set_muted(&self, muted: bool) {
        self.ring.set_muted(muted);
    }
}
