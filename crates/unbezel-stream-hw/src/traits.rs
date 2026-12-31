//! Core hardware streaming traits (`VideoCaptureSource`, `HardwareVideoEncoder`,
//! `HardwareVideoDecoder`).

use std::fmt;
use std::time::Duration;

use crate::error::HwResult;
use crate::types::{
    AudioChunkMeta, CapturedFrame, CursorSnapshot, DecodeConfig, DecodedFrame, EncodeConfig,
    EncodedSlice,
};

/// Continuous low-latency desktop frame capture source.
pub trait VideoCaptureSource: Send + fmt::Debug {
    /// Starts continuous frame capture.
    fn start(&mut self) -> HwResult<()>;

    /// Stops capture and releases any buffered GPU/OS surfaces.
    fn stop(&mut self) -> HwResult<()>;

    /// Blocks up to `timeout` for the next captured frame.
    fn next_frame(&mut self, timeout: Duration) -> HwResult<CapturedFrame>;

    /// Returns true for sources that generate a new frame on every poll,
    /// even when rendering takes as long as a display refresh. The sender
    /// must schedule these polls itself.
    fn is_demand_driven(&self) -> bool {
        false
    }

    /// Drains any synchronized 48 kHz stereo interleaved `i16` PCM audio samples captured by
    /// the same OS capture session (e.g. macOS `ScreenCaptureKit` audio). Returns sample count appended.
    fn drain_audio_pcm(&mut self, _out_pcm_i16: &mut Vec<i16>) -> usize {
        0
    }

    /// Returns `true` while the capture session is actively running.
    fn is_running(&self) -> bool;
}

/// Decoupled host OS hardware cursor position & shape capture source.
pub trait CursorCaptureSource: Send + fmt::Debug {
    /// Captures the current OS cursor state relative to the target display.
    ///
    /// Implementations should omit `bgra_pixels` (returning `None`) whenever `shape_id`
    /// matches `last_shape_id` so unchanged cursor shapes incur zero bitmap copy overhead.
    fn capture(&mut self, last_shape_id: u64) -> Option<CursorSnapshot>;
}

/// Low-latency host system audio loopback capture source (48 kHz stereo interleaved `i16`).
pub trait AudioCaptureSource: Send + fmt::Debug {
    /// Starts continuous audio loopback capture.
    fn start(&mut self) -> HwResult<()>;

    /// Stops capture and releases OS audio handles.
    fn stop(&mut self) -> HwResult<()>;

    /// Non-blocking drain of newly captured 48 kHz stereo interleaved `i16` samples into `out_pcm_i16`.
    fn drain_pcm(&mut self, out_pcm_i16: &mut Vec<i16>) -> HwResult<Option<AudioChunkMeta>>;
}

/// Low-latency viewer audio playback sink (48 kHz stereo interleaved `i16`).
pub trait AudioRenderSink: Send + fmt::Debug {
    /// Starts the audio output device.
    fn start(&mut self) -> HwResult<()>;

    /// Stops playback and releases OS audio handles.
    fn stop(&mut self) -> HwResult<()>;

    /// Enqueues decoded interleaved `i16` PCM samples for low-latency playout.
    fn write_pcm(&mut self, pcm_i16: &[i16], channels: u8, sample_rate_hz: u32) -> HwResult<()>;

    /// Toggles instant output muting without tearing down the audio stream.
    fn set_muted(&self, muted: bool);
}

/// Low-latency hardware (or synthetic) video encoder producing Annex-B / AVCC slices.
pub trait HardwareVideoEncoder: Send + fmt::Debug {
    /// Active encoder configuration.
    fn config(&self) -> &EncodeConfig;

    /// Returns `true` when backed by dedicated silicon video encoding hardware.
    fn is_hardware_accelerated(&self) -> bool;

    /// Returns the effective chroma subsampling format active on the underlying encoder session
    /// (may reflect a fallback from `Yuv444` to `Yuv420` when hardware lacks 4:4:4 support).
    fn effective_chroma_format(&self) -> crate::types::ChromaFormat {
        self.config().chroma_format
    }

    /// Returns the effective component bit depth active on the underlying encoder session.
    fn effective_bit_depth(&self) -> crate::types::BitDepth {
        self.config().bit_depth
    }

    /// Dynamically updates target average bitrate (and rate limits) without recreating the session.
    fn set_bitrate(&mut self, bitrate_bps: u32) -> HwResult<()>;

    /// Requests that the next encoded frame emit an IDR keyframe with parameter sets.
    fn force_keyframe(&mut self);

    /// Returns `true` when this encoder natively manages hardware Long-Term Reference (LTR) slots
    /// in `encode_frame_with_ltr` without falling back to full IDR frames.
    fn supports_native_ltr(&self) -> bool {
        false
    }

    /// Returns the number of distinct physical Long-Term Reference (LTR) slots currently available
    /// on this encoder (`0` when native hardware LTR is unavailable or has been disabled).
    ///
    /// Callers must constrain logical LTR slot indices strictly to `0..self.max_ltr_slots()` so
    /// physical hardware slots are never aliased. If an encoder disables native LTR at runtime
    /// (for example after an MFT fails to honor or confirm an LTR directive), both
    /// [`Self::supports_native_ltr`] and [`Self::max_ltr_slots`] reflect the disabled state
    /// (`false` and `0`).
    fn max_ltr_slots(&self) -> usize {
        0
    }

    /// Requests a gradual non-IDR intra-refresh recovery wave spanning `refresh_frames` frames
    /// to clear visual corruption without a bandwidth-spiking IDR keyframe.
    ///
    /// Returns `true` if the encoder accepted the intra-refresh wave; returns `false` if
    /// unsupported so callers can fall back to [`Self::force_keyframe`].
    fn request_intra_refresh(&mut self, _refresh_frames: u32) -> bool {
        false
    }

    /// Dynamically reconfigures the encoder for a new source resolution mid-stream and forces a
    /// clean IDR keyframe with updated parameter sets.
    fn reconfigure_resolution(&mut self, width: u32, height: u32) -> HwResult<()> {
        if width == self.config().width && height == self.config().height {
            return Ok(());
        }
        self.force_keyframe();
        Err(crate::error::HwError::Unsupported(format!(
            "video encoder does not support in-place resize to {width}x{height}"
        )))
    }

    /// Encodes a single captured frame with zero look-ahead buffering and returns its slice(s).
    fn encode_frame(&mut self, frame: &CapturedFrame) -> HwResult<Vec<EncodedSlice>>;

    /// Encodes a single captured frame with optional Long-Term Reference (LTR) marking and
    /// recovery directives.
    ///
    /// - `mark_ltr_slot`: when `Some(slot)`, requests marking this encoded frame as a long-term
    ///   reference candidate for `slot` (`EncodedSlice::is_ltr = true`).
    /// - `recover_ltr_slot`: when `Some(slot)`, requests encoding a recovery frame referencing
    ///   the previously acknowledged LTR `slot`, falling back to a forced IDR keyframe when
    ///   hardware LTR is unavailable or `slot` has not been acknowledged.
    fn encode_frame_with_ltr(
        &mut self,
        frame: &CapturedFrame,
        mark_ltr_slot: Option<u8>,
        recover_ltr_slot: Option<u8>,
    ) -> HwResult<Vec<EncodedSlice>> {
        let _ = mark_ltr_slot;
        if recover_ltr_slot.is_some() {
            self.force_keyframe();
        }
        self.encode_frame(frame)
    }

    /// Returns `true` when the immediately preceding [`Self::encode_frame`] or
    /// [`Self::encode_frame_with_ltr`] returned an empty slice list strictly because the
    /// hardware rate controller cleanly skipped a non-keyframe frame (e.g. `VideoToolbox`
    /// `kVTEncodeInfo_FrameDropped`) without corrupting the encoder/decoder DPB reference chain.
    ///
    /// Callers may safely skip transmitting that frame and retry on the next capture without
    /// resetting LTR state or forcing an IDR keyframe.
    fn last_encode_dropped_cleanly(&self) -> bool {
        false
    }

    /// Flushes any remaining in-flight frames from the encoder pipeline.
    fn flush(&mut self) -> HwResult<Vec<EncodedSlice>>;
}

/// Low-latency hardware (or synthetic) video decoder outputting zero-copy GPU/CPU surfaces.
pub trait HardwareVideoDecoder: Send + fmt::Debug {
    /// Active decoder configuration.
    fn config(&self) -> &DecodeConfig;

    /// Returns `true` when backed by dedicated silicon video decoding hardware.
    fn is_hardware_accelerated(&self) -> bool;

    /// Feeds one encoded slice / access unit and returns a [`DecodedFrame`] as soon as available.
    fn decode_slice(&mut self, slice: &EncodedSlice) -> HwResult<Option<DecodedFrame>>;

    /// Non-blocking poll for asynchronously decoded frames that completed after the last
    /// [`Self::decode_slice`] call returned `Ok(None)` (e.g. async Media Foundation HW decoders).
    fn poll_output(&mut self) -> HwResult<Option<DecodedFrame>> {
        Ok(None)
    }

    /// Flushes any pending frames buffered inside the decoder.
    fn flush(&mut self) -> HwResult<Vec<DecodedFrame>>;
}
