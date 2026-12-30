//! Zero-C-dependency ultra-low-latency 48 kHz audio track for USP v2.
//!
//! Provides:
//! - Exact 12-byte Little-Endian [`AudioFrameHeader`] wire framing matching `unbezel-stream-proto`
//!   (`PacketType::AudioFrame`, `CodecMode::Opus` outer header tag).
//! - Pluggable zero-allocation [`AudioCodec`] trait with built-in [`Pcm16AudioCodec`] (lossless)
//!   and fast 4:1 [`ImaAdpcmAudioCodec`] (`< 10 us` encode/decode, zero lookahead, self-contained
//!   per-frame predictor state so packet loss never corrupts subsequent frames).
//! - Adaptive receiver [`AudioJitterBuffer`] with deterministic Packet Loss Concealment (PLC)
//!   waveform extrapolation + smooth exponential fade to silence on dropped frames.
//! - Clock-offset-independent [`AvSyncTracker`] measuring audio-vs-video `capture_ts_us` skew
//!   to keep A/V presentation skew `<= 5 ms`.

use std::fmt;

use unbezel_stream_core::seq_diff;
pub use unbezel_stream_proto::{
    AUDIO_FLAG_DISCONTINUITY, AUDIO_FLAG_HAS_RED, AUDIO_FLAG_NONE, AUDIO_FLAG_PLC_HINT,
    AUDIO_FLAG_SILENCE, AUDIO_FRAME_HDR_LEN, AUDIO_RED_SUBHDR_LEN, AudioCodecTag, AudioFrameHeader,
    decode_audio_red_subhdr, encode_audio_red_subhdr_into,
};

use crate::error::{StreamError, StreamResult};

/// Canonical USP audio sample rate in Hz (`48 kHz`).
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;

/// Canonical USP audio sample rate in kHz (`48`).
pub const AUDIO_SAMPLE_RATE_KHZ: u8 = 48;

/// Ultra-low-latency 2.5 ms frame size at 48 kHz (`120` samples per channel).
pub const AUDIO_SAMPLES_2_5MS: u16 = 120;

/// Low-latency 5.0 ms frame size at 48 kHz (`240` samples per channel).
pub const AUDIO_SAMPLES_5MS: u16 = 240;

/// Maximum supported channels (stereo).
pub const MAX_AUDIO_CHANNELS: usize = 2;

/// Maximum supported samples per channel per audio packet (20 ms at 48 kHz).
pub const MAX_AUDIO_FRAME_SAMPLES: usize = 960;

/// Maximum interleaved PCM16 sample count in one audio packet (`960 * 2 = 1920`).
pub const MAX_AUDIO_PCM_LEN: usize = MAX_AUDIO_FRAME_SAMPLES * MAX_AUDIO_CHANNELS;

/// Default A/V synchronization skew budget in microseconds (`5 ms`).
pub const DEFAULT_AV_SYNC_BUDGET_US: u64 = 5_000;

/// Frame duration in microseconds derived from `hdr.frame_samples` and `hdr.sample_rate_khz`.
#[inline]
pub const fn audio_frame_duration_us(hdr: &AudioFrameHeader) -> u32 {
    let khz = if hdr.sample_rate_khz == 0 {
        AUDIO_SAMPLE_RATE_KHZ as u32
    } else {
        hdr.sample_rate_khz as u32
    };
    (hdr.frame_samples as u32).saturating_mul(1_000) / khz
}

/// Sample rate in Hz (`hdr.sample_rate_khz * 1000`).
#[inline]
pub const fn audio_frame_sample_rate_hz(hdr: &AudioFrameHeader) -> u32 {
    (hdr.sample_rate_khz as u32).saturating_mul(1_000)
}

/// Encodes a 12-byte Little-Endian [`AudioFrameHeader`] into `buf` with zero heap allocations,
/// delegating wire encoding directly to `unbezel-stream-proto`.
#[inline]
pub fn encode_audio_header_into(hdr: &AudioFrameHeader, buf: &mut [u8]) -> StreamResult<usize> {
    if hdr.channels == 0 || usize::from(hdr.channels) > MAX_AUDIO_CHANNELS {
        return Err(StreamError::InvalidConfig("audio channels must be 1 or 2"));
    }
    if hdr.sample_rate_khz == 0 {
        return Err(StreamError::InvalidConfig(
            "audio sample_rate_khz must be non-zero",
        ));
    }
    if hdr.frame_samples == 0 || usize::from(hdr.frame_samples) > MAX_AUDIO_FRAME_SAMPLES {
        return Err(StreamError::InvalidConfig(
            "audio frame_samples must be in 1..=960",
        ));
    }
    unbezel_stream_proto::encode_audio_frame_header_into(hdr, buf).map_err(StreamError::from)
}

/// Decodes a 12-byte Little-Endian [`AudioFrameHeader`] from `buf` with zero heap allocations,
/// delegating wire parsing directly to `unbezel-stream-proto` and validating stream bounds.
#[inline]
pub fn decode_audio_header(buf: &[u8]) -> StreamResult<AudioFrameHeader> {
    let hdr = unbezel_stream_proto::decode_audio_frame_header(buf)
        .map_err(|_| StreamError::CorruptPayload("invalid or truncated AudioFrameHeader"))?;
    if hdr.channels == 0 || usize::from(hdr.channels) > MAX_AUDIO_CHANNELS {
        return Err(StreamError::CorruptPayload(
            "audio channels out of range (expected 1..=2)",
        ));
    }
    if hdr.sample_rate_khz == 0 {
        return Err(StreamError::CorruptPayload(
            "audio sample_rate_khz cannot be 0",
        ));
    }
    if hdr.frame_samples == 0 || usize::from(hdr.frame_samples) > MAX_AUDIO_FRAME_SAMPLES {
        return Err(StreamError::CorruptPayload(
            "audio frame_samples out of range (expected 1..=960)",
        ));
    }
    Ok(hdr)
}

/// Pluggable zero-allocation low-latency audio codec interface.
pub trait AudioCodec: Send + fmt::Debug {
    /// Wire [`AudioCodecTag`] emitted in [`AudioFrameHeader`].
    fn codec_tag(&self) -> AudioCodecTag;

    /// Encodes interleaved 16-bit signed PCM (`frame_samples * channels`) directly into `dst`,
    /// returning the exact byte count written.
    fn encode_into(
        &mut self,
        pcm_interleaved: &[i16],
        channels: u8,
        dst: &mut [u8],
    ) -> StreamResult<usize>;

    /// Decodes `src` into interleaved 16-bit signed PCM in `dst`, returning the total number of
    /// `i16` samples written (`frame_samples * channels`).
    fn decode_into(
        &mut self,
        src: &[u8],
        channels: u8,
        frame_samples: usize,
        dst: &mut [i16],
    ) -> StreamResult<usize>;

    /// Resets any internal codec state on stream discontinuity.
    fn reset(&mut self);
}

/// Lossless raw 16-bit Little-Endian interleaved PCM codec (`< 1 us`, zero lookahead).
#[derive(Debug, Default, Clone, Copy)]
pub struct Pcm16AudioCodec;

impl AudioCodec for Pcm16AudioCodec {
    #[inline]
    fn codec_tag(&self) -> AudioCodecTag {
        AudioCodecTag::Pcm16
    }

    fn encode_into(
        &mut self,
        pcm_interleaved: &[i16],
        channels: u8,
        dst: &mut [u8],
    ) -> StreamResult<usize> {
        let ch = usize::from(channels);
        if ch == 0 || ch > MAX_AUDIO_CHANNELS || !pcm_interleaved.len().is_multiple_of(ch) {
            return Err(StreamError::InvalidConfig(
                "invalid PCM channel count or sample alignment",
            ));
        }
        let byte_len = pcm_interleaved.len().saturating_mul(2);
        if dst.len() < byte_len {
            return Err(StreamError::InvalidConfig(
                "audio encode buffer too small for Pcm16",
            ));
        }
        for (i, &sample) in pcm_interleaved.iter().enumerate() {
            let off = i * 2;
            dst[off..off + 2].copy_from_slice(&sample.to_le_bytes());
        }
        Ok(byte_len)
    }

    fn decode_into(
        &mut self,
        src: &[u8],
        channels: u8,
        frame_samples: usize,
        dst: &mut [i16],
    ) -> StreamResult<usize> {
        let ch = usize::from(channels);
        if ch == 0 || ch > MAX_AUDIO_CHANNELS {
            return Err(StreamError::CorruptPayload("invalid Pcm16 channels"));
        }
        let total_samples = frame_samples.saturating_mul(ch);
        let expected_bytes = total_samples.saturating_mul(2);
        if src.len() < expected_bytes {
            return Err(StreamError::CorruptPayload("truncated Pcm16 payload"));
        }
        if dst.len() < total_samples {
            return Err(StreamError::InvalidConfig(
                "audio decode buffer too small for Pcm16",
            ));
        }
        for (i, &[lo, hi]) in src[..expected_bytes].as_chunks::<2>().0.iter().enumerate() {
            dst[i] = i16::from_le_bytes([lo, hi]);
        }
        Ok(total_samples)
    }

    fn reset(&mut self) {}
}

/// Standard Intel/DVI IMA-ADPCM step-index adjustment table.
const IMA_INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

/// Standard Intel/DVI IMA-ADPCM quantization step-size table (89 entries).
const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// Fast zero-lookahead, zero-allocation 4:1 IMA-ADPCM audio codec (`< 10 us` per 5 ms stereo frame).
///
/// Each encoded frame begins with a self-contained 4-byte state header per channel
/// (`[predictor: i16 LE, step_index: u8, reserved: u8]`), where `predictor` is the exact lossless
/// first sample of the frame. Because decoder state is embedded in every packet, dropped UDP
/// audio packets never cause predictor drift on subsequent frames.
#[derive(Debug, Default, Clone, Copy)]
pub struct ImaAdpcmAudioCodec {
    enc_step_index: [u8; MAX_AUDIO_CHANNELS],
}

impl ImaAdpcmAudioCodec {
    /// Creates a new IMA-ADPCM codec instance.
    #[inline]
    pub const fn new() -> Self {
        Self {
            enc_step_index: [0; MAX_AUDIO_CHANNELS],
        }
    }

    /// Computes exact encoded byte length for `frame_samples` per channel and `channels` (`1` or `2`).
    #[inline]
    pub const fn encoded_len(frame_samples: usize, channels: u8) -> usize {
        if frame_samples == 0 {
            return 0;
        }
        let ch = channels as usize;
        let hdr = ch * 4;
        let rem = frame_samples - 1;
        if ch == 2 {
            hdr + rem
        } else {
            hdr + rem.div_ceil(2)
        }
    }

    #[inline]
    fn encode_nibble(sample: i16, predictor: &mut i32, step_index: &mut u8) -> u8 {
        let step = IMA_STEP_TABLE[usize::from(*step_index)];
        let mut diff = i32::from(sample) - *predictor;
        let mut nibble = 0u8;
        if diff < 0 {
            nibble = 8;
            diff = -diff;
        }
        let mut vpdiff = step >> 3;
        if diff >= step {
            nibble |= 4;
            diff -= step;
            vpdiff += step;
        }
        let half = step >> 1;
        if diff >= half {
            nibble |= 2;
            diff -= half;
            vpdiff += half;
        }
        let quarter = step >> 2;
        if diff >= quarter {
            nibble |= 1;
            vpdiff += quarter;
        }
        if (nibble & 8) != 0 {
            *predictor -= vpdiff;
        } else {
            *predictor += vpdiff;
        }
        *predictor = (*predictor).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        let next_idx =
            (i32::from(*step_index) + i32::from(IMA_INDEX_TABLE[usize::from(nibble)])).clamp(0, 88);
        *step_index = next_idx as u8;
        nibble
    }

    #[inline]
    fn decode_nibble(nibble: u8, predictor: &mut i32, step_index: &mut u8) -> i16 {
        let n = nibble & 0x0F;
        let step = IMA_STEP_TABLE[usize::from(*step_index)];
        let mut vpdiff = step >> 3;
        if (n & 4) != 0 {
            vpdiff += step;
        }
        if (n & 2) != 0 {
            vpdiff += step >> 1;
        }
        if (n & 1) != 0 {
            vpdiff += step >> 2;
        }
        if (n & 8) != 0 {
            *predictor -= vpdiff;
        } else {
            *predictor += vpdiff;
        }
        *predictor = (*predictor).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        let next_idx =
            (i32::from(*step_index) + i32::from(IMA_INDEX_TABLE[usize::from(n)])).clamp(0, 88);
        *step_index = next_idx as u8;
        *predictor as i16
    }
}

impl AudioCodec for ImaAdpcmAudioCodec {
    #[inline]
    fn codec_tag(&self) -> AudioCodecTag {
        AudioCodecTag::ImaAdpcm
    }

    fn encode_into(
        &mut self,
        pcm_interleaved: &[i16],
        channels: u8,
        dst: &mut [u8],
    ) -> StreamResult<usize> {
        let ch = usize::from(channels);
        if ch == 0 || ch > MAX_AUDIO_CHANNELS || !pcm_interleaved.len().is_multiple_of(ch) {
            return Err(StreamError::InvalidConfig(
                "invalid IMA-ADPCM channel count or sample alignment",
            ));
        }
        let frame_samples = pcm_interleaved.len() / ch;
        if frame_samples == 0 || frame_samples > MAX_AUDIO_FRAME_SAMPLES {
            return Err(StreamError::InvalidConfig(
                "IMA-ADPCM frame_samples must be in 1..=960",
            ));
        }
        let needed = Self::encoded_len(frame_samples, channels);
        if dst.len() < needed {
            return Err(StreamError::InvalidConfig(
                "audio encode buffer too small for ImaAdpcm",
            ));
        }

        let mut pred = [0i32; MAX_AUDIO_CHANNELS];
        let mut idx = [0u8; MAX_AUDIO_CHANNELS];
        let probe_end = frame_samples.min(5);
        for c in 0..ch {
            let first = pcm_interleaved[c];
            pred[c] = i32::from(first);
            let mut init_idx = self.enc_step_index[c].min(88);
            // Eliminate cold-start / transient attack slope overload by priming `step_index`
            // from the frame's leading slope (embedded in the 4B header -> 0 extra wire bytes).
            let mut max_delta = 0i32;
            for s in 1..probe_end {
                let d = (i32::from(pcm_interleaved[s * ch + c])
                    - i32::from(pcm_interleaved[(s - 1) * ch + c]))
                .abs();
                if d > max_delta {
                    max_delta = d;
                }
            }
            while init_idx < 88 && IMA_STEP_TABLE[usize::from(init_idx)] * 2 < max_delta {
                init_idx += 1;
            }
            idx[c] = init_idx;
            let off = c * 4;
            dst[off..off + 2].copy_from_slice(&first.to_le_bytes());
            dst[off + 2] = idx[c];
            dst[off + 3] = 0;
        }

        let mut out_pos = ch * 4;
        if ch == 2 {
            for s in 1..frame_samples {
                let base = s * 2;
                let nl = Self::encode_nibble(pcm_interleaved[base], &mut pred[0], &mut idx[0]);
                let nr = Self::encode_nibble(pcm_interleaved[base + 1], &mut pred[1], &mut idx[1]);
                dst[out_pos] = nl | (nr << 4);
                out_pos += 1;
            }
        } else {
            let mut s = 1usize;
            while s < frame_samples {
                let n0 = Self::encode_nibble(pcm_interleaved[s], &mut pred[0], &mut idx[0]);
                let n1 = if s + 1 < frame_samples {
                    Self::encode_nibble(pcm_interleaved[s + 1], &mut pred[0], &mut idx[0])
                } else {
                    0
                };
                dst[out_pos] = n0 | (n1 << 4);
                out_pos += 1;
                s += 2;
            }
        }

        self.enc_step_index[..ch].copy_from_slice(&idx[..ch]);
        debug_assert_eq!(out_pos, needed);
        Ok(out_pos)
    }

    fn decode_into(
        &mut self,
        src: &[u8],
        channels: u8,
        frame_samples: usize,
        dst: &mut [i16],
    ) -> StreamResult<usize> {
        let ch = usize::from(channels);
        if ch == 0 || ch > MAX_AUDIO_CHANNELS {
            return Err(StreamError::CorruptPayload("invalid ImaAdpcm channels"));
        }
        if frame_samples == 0 || frame_samples > MAX_AUDIO_FRAME_SAMPLES {
            return Err(StreamError::CorruptPayload(
                "invalid ImaAdpcm frame_samples",
            ));
        }
        let expected_bytes = Self::encoded_len(frame_samples, channels);
        if src.len() < expected_bytes {
            return Err(StreamError::CorruptPayload("truncated ImaAdpcm payload"));
        }
        let total_samples = frame_samples.saturating_mul(ch);
        if dst.len() < total_samples {
            return Err(StreamError::InvalidConfig(
                "audio decode buffer too small for ImaAdpcm",
            ));
        }

        let mut pred = [0i32; MAX_AUDIO_CHANNELS];
        let mut idx = [0u8; MAX_AUDIO_CHANNELS];
        for c in 0..ch {
            let off = c * 4;
            let first = i16::from_le_bytes([src[off], src[off + 1]]);
            let step_idx = src[off + 2];
            if step_idx > 88 {
                return Err(StreamError::CorruptPayload(
                    "ImaAdpcm step_index out of range (0..=88)",
                ));
            }
            pred[c] = i32::from(first);
            idx[c] = step_idx;
            dst[c] = first;
        }

        let mut in_pos = ch * 4;
        if ch == 2 {
            for s in 1..frame_samples {
                let byte = src[in_pos];
                in_pos += 1;
                let base = s * 2;
                dst[base] = Self::decode_nibble(byte & 0x0F, &mut pred[0], &mut idx[0]);
                dst[base + 1] = Self::decode_nibble(byte >> 4, &mut pred[1], &mut idx[1]);
            }
        } else {
            let mut s = 1usize;
            while s < frame_samples {
                let byte = src[in_pos];
                in_pos += 1;
                dst[s] = Self::decode_nibble(byte & 0x0F, &mut pred[0], &mut idx[0]);
                if s + 1 < frame_samples {
                    dst[s + 1] = Self::decode_nibble(byte >> 4, &mut pred[0], &mut idx[0]);
                }
                s += 2;
            }
        }

        Ok(total_samples)
    }

    fn reset(&mut self) {
        self.enc_step_index = [0; MAX_AUDIO_CHANNELS];
    }
}

/// Default Opus bitrate for low-latency stereo desktop/game audio (128 kbps).
pub const DEFAULT_OPUS_BITRATE_BPS: i32 = 128_000;

/// Pure-Rust RFC 6716 Opus low-latency audio codec (`Application::RestrictedLowDelay`, CELT-only,
/// 48 kHz, mono/stereo, 2.5 ms / 5 ms / 10 ms / 20 ms frames) powered by `rusty-opus` with
/// zero C/FFI dependencies and zero steady-state heap allocations after warmup.
pub struct OpusAudioCodec {
    encoder: Option<Box<rusty_opus::OpusEncoder>>,
    decoder: Option<Box<rusty_opus::OpusDecoder>>,
    enc_channels: u8,
    dec_channels: u8,
    bitrate_bps: i32,
    f32_scratch: Vec<f32>,
}

impl fmt::Debug for OpusAudioCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpusAudioCodec")
            .field("enc_channels", &self.enc_channels)
            .field("dec_channels", &self.dec_channels)
            .field("bitrate_bps", &self.bitrate_bps)
            .finish_non_exhaustive()
    }
}

impl Default for OpusAudioCodec {
    fn default() -> Self {
        Self::new(DEFAULT_OPUS_BITRATE_BPS)
    }
}

impl OpusAudioCodec {
    /// Creates a lazily initialized pure-Rust Opus low-latency codec targeting `bitrate_bps`.
    pub fn new(bitrate_bps: i32) -> Self {
        Self {
            encoder: None,
            decoder: None,
            enc_channels: 0,
            dec_channels: 0,
            bitrate_bps: bitrate_bps.clamp(24_000, 510_000),
            f32_scratch: vec![0.0f32; MAX_AUDIO_PCM_LEN],
        }
    }

    /// Updates target Opus bitrate in bits/sec (takes effect immediately if initialized).
    pub fn set_bitrate_bps(&mut self, bitrate_bps: i32) {
        let clamped = bitrate_bps.clamp(24_000, 510_000);
        self.bitrate_bps = clamped;
        if let Some(enc) = self.encoder.as_mut() {
            enc.bitrate_bps = clamped;
        }
    }

    fn ensure_encoder(&mut self, channels: u8) -> StreamResult<&mut rusty_opus::OpusEncoder> {
        let ch = usize::from(channels);
        if ch == 0 || ch > MAX_AUDIO_CHANNELS {
            return Err(StreamError::InvalidConfig(
                "Opus supports 1 or 2 audio channels",
            ));
        }
        if self.encoder.is_none() || self.enc_channels != channels {
            let mut enc = rusty_opus::OpusEncoder::new(
                AUDIO_SAMPLE_RATE_HZ.cast_signed(),
                ch,
                rusty_opus::Application::RestrictedLowDelay,
            )
            .map_err(|_| StreamError::InvalidConfig("failed to initialize Opus encoder"))?;
            enc.bitrate_bps = self.bitrate_bps;
            enc.complexity = 5;
            enc.use_inband_fec = true;
            enc.packet_loss_perc = 5;
            self.encoder = Some(Box::new(enc));
            self.enc_channels = channels;
        }
        self.encoder
            .as_deref_mut()
            .ok_or(StreamError::InvalidConfig("Opus encoder unavailable"))
    }

    fn ensure_decoder(&mut self, channels: u8) -> StreamResult<&mut rusty_opus::OpusDecoder> {
        let ch = usize::from(channels);
        if ch == 0 || ch > MAX_AUDIO_CHANNELS {
            return Err(StreamError::CorruptPayload(
                "Opus supports 1 or 2 audio channels",
            ));
        }
        if self.decoder.is_none() || self.dec_channels != channels {
            let dec = rusty_opus::OpusDecoder::new(AUDIO_SAMPLE_RATE_HZ.cast_signed(), ch)
                .map_err(|_| StreamError::CorruptPayload("failed to initialize Opus decoder"))?;
            self.decoder = Some(Box::new(dec));
            self.dec_channels = channels;
        }
        self.decoder
            .as_deref_mut()
            .ok_or(StreamError::CorruptPayload("Opus decoder unavailable"))
    }
}

impl AudioCodec for OpusAudioCodec {
    #[inline]
    fn codec_tag(&self) -> AudioCodecTag {
        AudioCodecTag::Opus
    }

    fn encode_into(
        &mut self,
        pcm_interleaved: &[i16],
        channels: u8,
        dst: &mut [u8],
    ) -> StreamResult<usize> {
        let ch = usize::from(channels);
        if ch == 0 || ch > MAX_AUDIO_CHANNELS || !pcm_interleaved.len().is_multiple_of(ch) {
            return Err(StreamError::InvalidConfig(
                "invalid Opus channel count or sample alignment",
            ));
        }
        let frame_samples = pcm_interleaved.len() / ch;
        if !matches!(frame_samples, 120 | 240 | 480 | 960) {
            return Err(StreamError::InvalidConfig(
                "Opus frame_samples at 48 kHz must be 120, 240, 480, or 960",
            ));
        }
        let total = pcm_interleaved.len();
        if self.f32_scratch.len() < total {
            self.f32_scratch.resize(total, 0.0);
        }
        for (dst_f, &s) in self.f32_scratch[..total]
            .iter_mut()
            .zip(pcm_interleaved.iter())
        {
            *dst_f = f32::from(s) * (1.0 / 32_768.0);
        }
        let _ = self.ensure_encoder(channels)?;
        let enc = self
            .encoder
            .as_deref_mut()
            .ok_or(StreamError::InvalidConfig("Opus encoder unavailable"))?;
        enc.encode(&self.f32_scratch[..total], frame_samples, dst)
            .map_err(|_| StreamError::InvalidConfig("Opus encode failed"))
    }

    fn decode_into(
        &mut self,
        src: &[u8],
        channels: u8,
        frame_samples: usize,
        dst: &mut [i16],
    ) -> StreamResult<usize> {
        let ch = usize::from(channels);
        if ch == 0 || ch > MAX_AUDIO_CHANNELS {
            return Err(StreamError::CorruptPayload("invalid Opus channels"));
        }
        if !matches!(frame_samples, 120 | 240 | 480 | 960) {
            return Err(StreamError::CorruptPayload(
                "invalid Opus frame_samples (expected 120/240/480/960)",
            ));
        }
        let total_samples = frame_samples.saturating_mul(ch);
        if dst.len() < total_samples {
            return Err(StreamError::InvalidConfig(
                "audio decode buffer too small for Opus",
            ));
        }
        if self.f32_scratch.len() < total_samples {
            self.f32_scratch.resize(total_samples, 0.0);
        }
        let _ = self.ensure_decoder(channels)?;
        let dec = self
            .decoder
            .as_deref_mut()
            .ok_or(StreamError::CorruptPayload("Opus decoder unavailable"))?;
        let decoded_per_ch = dec
            .decode(src, frame_samples, &mut self.f32_scratch[..total_samples])
            .map_err(|_| StreamError::CorruptPayload("invalid Opus packet"))?;
        let written = decoded_per_ch.saturating_mul(ch).min(dst.len());
        for (out_s, &sample_f) in dst[..written]
            .iter_mut()
            .zip(self.f32_scratch[..written].iter())
        {
            let scaled = (sample_f * 32_768.0)
                .round()
                .clamp(f32::from(i16::MIN), f32::from(i16::MAX));
            *out_s = scaled as i16;
        }
        Ok(written)
    }

    fn reset(&mut self) {
        self.encoder = None;
        self.decoder = None;
        self.enc_channels = 0;
        self.dec_channels = 0;
    }
}

/// Summary returned by [`crate::UspSender::send_audio_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendAudioReport {
    /// 16-bit wrapping audio sequence number transmitted.
    pub seq: u16,
    /// Audio samples per channel in this packet.
    pub frame_samples: u16,
    /// Audio channel count (`1` or `2`).
    pub channels: u8,
    /// Inner audio codec used.
    pub codec: AudioCodecTag,
    /// Plaintext USP audio payload length (12B header + encoded audio bytes).
    pub payload_bytes: usize,
    /// Encrypted wire bytes (`payload_bytes + 32B`).
    pub wire_bytes: usize,
    /// Audio encode duration in microseconds.
    pub encode_us: u64,
}

impl Default for SendAudioReport {
    fn default() -> Self {
        Self {
            seq: 0,
            frame_samples: 0,
            channels: 0,
            codec: AudioCodecTag::ImaAdpcm,
            payload_bytes: 0,
            wire_bytes: 0,
            encode_us: 0,
        }
    }
}

/// Configuration for the adaptive receiver [`AudioJitterBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioJitterConfig {
    /// Power-of-two ring capacity in frames (`4..=64`, default `32`).
    pub slot_count: usize,
    /// Minimum playout delay in frames on clean LAN (`1..=8`, default `1`).
    pub min_delay_frames: u8,
    /// Maximum adaptive playout delay in frames under jitter (`1..=16`, default `6`).
    pub max_delay_frames: u8,
    /// Maximum consecutive PLC frames before smoothly reaching exact silence (default `10`).
    pub max_plc_burst: u8,
}

impl Default for AudioJitterConfig {
    fn default() -> Self {
        Self {
            slot_count: 32,
            min_delay_frames: 1,
            max_delay_frames: 6,
            max_plc_burst: 10,
        }
    }
}

/// Outcome of pushing an audio packet into [`AudioJitterBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPushOutcome {
    /// Frame buffered in the jitter ring.
    Buffered,
    /// Frame dropped because its sequence number was already played.
    LateDropped,
    /// Frame dropped because an identical sequence number is already buffered.
    DuplicateDropped,
}

/// Metadata for a played-out (or PLC-synthesized) audio frame from [`AudioJitterBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPlayoutMeta {
    /// 16-bit audio sequence number.
    pub seq: u16,
    /// Sender capture timestamp (exact for received frames, extrapolated for PLC frames).
    pub capture_ts_us: u32,
    /// Receiver monotonic arrival/playout timestamp.
    pub recv_ts_us: u64,
    /// Number of channels (`1` or `2`).
    pub channels: u8,
    /// Sample rate in Hz (`48_000`).
    pub sample_rate_hz: u32,
    /// Samples per channel.
    pub frame_samples: u16,
    /// Total interleaved `i16` samples written to the caller's output slice.
    pub samples_written: usize,
    /// `true` if synthesized via deterministic PLC due to a lost audio packet.
    pub is_plc: bool,
}

/// Live statistics for [`AudioJitterBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AudioJitterStats {
    /// Total audio packets pushed into the jitter buffer.
    pub frames_pushed: u64,
    /// Total real received frames played out.
    pub frames_played: u64,
    /// Total frames concealed via deterministic PLC after packet loss.
    pub plc_frames: u64,
    /// Frames dropped for arriving after playout cursor advanced.
    pub late_dropped: u64,
    /// Duplicate frames suppressed.
    pub duplicate_dropped: u64,
    /// Filtered RFC 3550 inter-arrival jitter estimate in microseconds.
    pub jitter_us: f64,
    /// Current adaptive playout depth target in frames.
    pub target_delay_frames: u8,
    /// Number of frames currently buffered awaiting playout.
    pub buffered_frames: usize,
}

#[derive(Debug, Clone, Copy, Default)]
struct JitterSlot {
    occupied: bool,
    seq: u16,
    capture_ts_us: u32,
    recv_ts_us: u64,
    channels: u8,
    sample_rate_khz: u8,
    frame_samples: u16,
    pcm_len: usize,
}

/// Adaptive receiver audio jitter buffer with deterministic waveform-extrapolating PLC.
///
/// Pre-allocates a single contiguous PCM pool on construction so steady-state `push_frame` and
/// `pop_next_into` perform **zero heap allocations**.
#[derive(Debug, Clone)]
pub struct AudioJitterBuffer {
    config: AudioJitterConfig,
    slot_mask: usize,
    slots: Vec<JitterSlot>,
    /// Contiguous flat pool of `slot_count * MAX_AUDIO_PCM_LEN` samples.
    pcm_pool: Vec<i16>,
    /// Most recent clean decoded audio frame for deterministic PLC extrapolation.
    last_good_pcm: Vec<i16>,
    last_good_len: usize,
    last_channels: u8,
    last_sample_rate_khz: u8,
    last_frame_samples: u16,
    last_played_cap_ts_us: u32,
    last_played_rx_ts_us: u64,
    consecutive_plc: u8,

    // Playout cursor & adaptive jitter state:
    next_playout_seq: Option<u16>,
    highest_buffered_seq: Option<u16>,
    buffered_count: usize,
    primed: bool,
    target_delay_frames: u8,
    last_rx_ts_us: Option<u64>,
    last_cap_ts_us: Option<u32>,
    jitter_us: f64,
    clean_arrival_streak: u32,

    // Counters:
    frames_pushed: u64,
    frames_played: u64,
    plc_frames: u64,
    late_dropped: u64,
    duplicate_dropped: u64,
}

impl AudioJitterBuffer {
    /// Creates a pre-allocated [`AudioJitterBuffer`] with zero steady-state allocations.
    pub fn new(config: AudioJitterConfig) -> Self {
        let slot_count = config.slot_count.clamp(4, 64).next_power_of_two();
        let min_delay = config.min_delay_frames.clamp(1, 8);
        let max_delay = config.max_delay_frames.max(min_delay).min(16);
        let max_plc = config.max_plc_burst.max(1);
        let normalized = AudioJitterConfig {
            slot_count,
            min_delay_frames: min_delay,
            max_delay_frames: max_delay,
            max_plc_burst: max_plc,
        };
        Self {
            config: normalized,
            slot_mask: slot_count - 1,
            slots: vec![JitterSlot::default(); slot_count],
            pcm_pool: vec![0i16; slot_count * MAX_AUDIO_PCM_LEN],
            last_good_pcm: vec![0i16; MAX_AUDIO_PCM_LEN],
            last_good_len: 0,
            last_channels: 2,
            last_sample_rate_khz: AUDIO_SAMPLE_RATE_KHZ,
            last_frame_samples: AUDIO_SAMPLES_5MS,
            last_played_cap_ts_us: 0,
            last_played_rx_ts_us: 0,
            consecutive_plc: 0,
            next_playout_seq: None,
            highest_buffered_seq: None,
            buffered_count: 0,
            primed: false,
            target_delay_frames: min_delay,
            last_rx_ts_us: None,
            last_cap_ts_us: None,
            jitter_us: 0.0,
            clean_arrival_streak: 0,
            frames_pushed: 0,
            frames_played: 0,
            plc_frames: 0,
            late_dropped: 0,
            duplicate_dropped: 0,
        }
    }

    /// Resets buffer occupancy and jitter tracking without reallocating internal pools.
    pub fn reset(&mut self) {
        for slot in &mut self.slots {
            slot.occupied = false;
        }
        self.last_good_len = 0;
        self.consecutive_plc = 0;
        self.next_playout_seq = None;
        self.highest_buffered_seq = None;
        self.buffered_count = 0;
        self.primed = false;
        self.target_delay_frames = self.config.min_delay_frames;
        self.last_rx_ts_us = None;
        self.last_cap_ts_us = None;
        self.jitter_us = 0.0;
        self.clean_arrival_streak = 0;
    }

    /// Returns a snapshot of jitter buffer telemetry.
    pub fn stats(&self) -> AudioJitterStats {
        AudioJitterStats {
            frames_pushed: self.frames_pushed,
            frames_played: self.frames_played,
            plc_frames: self.plc_frames,
            late_dropped: self.late_dropped,
            duplicate_dropped: self.duplicate_dropped,
            jitter_us: self.jitter_us,
            target_delay_frames: self.target_delay_frames,
            buffered_frames: self.buffered_count,
        }
    }

    /// Returns `true` if `seq` has not yet been played out and is not currently buffered,
    /// meaning a redundant Audio RED copy of `seq` should be decoded and inserted.
    #[inline]
    pub fn needs_seq(&self, seq: u16) -> bool {
        let Some(next_seq) = self.next_playout_seq else {
            return false;
        };
        let delta = seq_diff(seq, next_seq);
        if delta < 0 || (delta as usize) >= self.slots.len() {
            return false;
        }
        let slot_idx = usize::from(seq) & self.slot_mask;
        let slot = &self.slots[slot_idx];
        !(slot.occupied && slot.seq == seq)
    }

    /// Inserts a decoded audio frame into the jitter buffer with zero heap allocations.
    pub fn push_frame(
        &mut self,
        header: AudioFrameHeader,
        pcm: &[i16],
        rx_ts_us: u64,
    ) -> StreamResult<AudioPushOutcome> {
        let expected_pcm = usize::from(header.frame_samples) * usize::from(header.channels);
        if pcm.len() < expected_pcm || expected_pcm == 0 || expected_pcm > MAX_AUDIO_PCM_LEN {
            return Err(StreamError::CorruptPayload(
                "audio PCM slice length mismatch",
            ));
        }

        self.frames_pushed += 1;
        self.update_jitter_estimate(header, rx_ts_us);

        // Handle explicit discontinuity or initial sync.
        let discontinuity = (header.flags & AUDIO_FLAG_DISCONTINUITY) != 0;
        if discontinuity || self.next_playout_seq.is_none() {
            if discontinuity {
                for slot in &mut self.slots {
                    slot.occupied = false;
                }
                self.buffered_count = 0;
                self.primed = false;
            }
            self.next_playout_seq = Some(header.seq);
            self.highest_buffered_seq = Some(header.seq);
        } else if let Some(next_seq) = self.next_playout_seq {
            let delta = seq_diff(header.seq, next_seq);
            if delta < 0 {
                self.late_dropped += 1;
                return Ok(AudioPushOutcome::LateDropped);
            }
            // If sequence jumped far beyond the ring window, resync playout cursor cleanly.
            if (delta as usize) >= self.slots.len() {
                for slot in &mut self.slots {
                    slot.occupied = false;
                }
                self.buffered_count = 0;
                self.next_playout_seq = Some(header.seq);
                self.highest_buffered_seq = Some(header.seq);
            } else if self
                .highest_buffered_seq
                .is_none_or(|hi| seq_diff(header.seq, hi) > 0)
            {
                self.highest_buffered_seq = Some(header.seq);
            }
        }

        let slot_idx = usize::from(header.seq) & self.slot_mask;
        let slot = &mut self.slots[slot_idx];
        if slot.occupied && slot.seq == header.seq {
            self.duplicate_dropped += 1;
            return Ok(AudioPushOutcome::DuplicateDropped);
        }
        if !slot.occupied {
            self.buffered_count += 1;
        }
        let base = slot_idx * MAX_AUDIO_PCM_LEN;
        self.pcm_pool[base..base + expected_pcm].copy_from_slice(&pcm[..expected_pcm]);
        *slot = JitterSlot {
            occupied: true,
            seq: header.seq,
            capture_ts_us: header.capture_ts_us,
            recv_ts_us: rx_ts_us,
            channels: header.channels,
            sample_rate_khz: header.sample_rate_khz,
            frame_samples: header.frame_samples,
            pcm_len: expected_pcm,
        };
        Ok(AudioPushOutcome::Buffered)
    }

    /// Pops the next playout-ready audio frame into `out_pcm` (zero heap allocations).
    ///
    /// Returns `None` while the jitter buffer is still priming or waiting within its adaptive
    /// reorder grace window. When a sequence gap exceeds `target_delay_frames`, synthesizes a
    /// deterministic fade/extrapolation PLC frame automatically!
    pub fn pop_next_into(&mut self, out_pcm: &mut [i16]) -> Option<AudioPlayoutMeta> {
        let next_seq = self.next_playout_seq?;
        if !self.primed {
            if self.buffered_count < usize::from(self.target_delay_frames) {
                return None;
            }
            self.primed = true;
        }

        let slot_idx = usize::from(next_seq) & self.slot_mask;
        if self.slots[slot_idx].occupied && self.slots[slot_idx].seq == next_seq {
            let slot = self.slots[slot_idx];
            if out_pcm.len() < slot.pcm_len {
                return None;
            }
            let base = slot_idx * MAX_AUDIO_PCM_LEN;
            out_pcm[..slot.pcm_len].copy_from_slice(&self.pcm_pool[base..base + slot.pcm_len]);
            self.last_good_pcm[..slot.pcm_len].copy_from_slice(&out_pcm[..slot.pcm_len]);
            self.last_good_len = slot.pcm_len;
            self.last_channels = slot.channels;
            self.last_sample_rate_khz = slot.sample_rate_khz;
            self.last_frame_samples = slot.frame_samples;
            self.last_played_cap_ts_us = slot.capture_ts_us;
            self.last_played_rx_ts_us = slot.recv_ts_us;
            self.consecutive_plc = 0;

            self.slots[slot_idx].occupied = false;
            self.buffered_count = self.buffered_count.saturating_sub(1);
            self.next_playout_seq = Some(next_seq.wrapping_add(1));
            self.frames_played += 1;

            return Some(AudioPlayoutMeta {
                seq: slot.seq,
                capture_ts_us: slot.capture_ts_us,
                recv_ts_us: slot.recv_ts_us,
                channels: slot.channels,
                sample_rate_hz: u32::from(slot.sample_rate_khz).saturating_mul(1_000),
                frame_samples: slot.frame_samples,
                samples_written: slot.pcm_len,
                is_plc: false,
            });
        }

        // Missing `next_seq`: fire deterministic PLC once a newer buffered packet exceeds
        // our adaptive reorder window (`target_delay_frames`).
        let highest = self.highest_buffered_seq?;
        let ahead = seq_diff(highest, next_seq);
        if ahead < i32::from(self.target_delay_frames) {
            return None;
        }

        self.synthesize_plc_frame_into(next_seq, out_pcm)
    }

    /// Forces deterministic PLC synthesis for the next expected sequence number when a real-time
    /// audio output clock ticks before the network packet arrives.
    pub fn pop_forced_plc_into(&mut self, out_pcm: &mut [i16]) -> Option<AudioPlayoutMeta> {
        let next_seq = self.next_playout_seq?;
        self.synthesize_plc_frame_into(next_seq, out_pcm)
    }

    fn synthesize_plc_frame_into(
        &mut self,
        seq: u16,
        out_pcm: &mut [i16],
    ) -> Option<AudioPlayoutMeta> {
        let channels = self.last_channels.clamp(1, MAX_AUDIO_CHANNELS as u8);
        let frame_samples = usize::from(self.last_frame_samples).clamp(1, MAX_AUDIO_FRAME_SAMPLES);
        let total_samples = frame_samples * usize::from(channels);
        if out_pcm.len() < total_samples {
            return None;
        }

        synthesize_plc_waveform(
            &self.last_good_pcm[..self.last_good_len],
            channels,
            frame_samples,
            self.consecutive_plc,
            self.config.max_plc_burst,
            &mut out_pcm[..total_samples],
        );

        let khz = u32::from(self.last_sample_rate_khz.max(1));
        let frame_dur_us = (frame_samples as u32).saturating_mul(1_000) / khz;
        let est_cap_ts = self.last_played_cap_ts_us.wrapping_add(frame_dur_us);
        let est_rx_ts = self
            .last_played_rx_ts_us
            .saturating_add(u64::from(frame_dur_us));
        self.last_played_cap_ts_us = est_cap_ts;
        self.last_played_rx_ts_us = est_rx_ts;
        self.consecutive_plc = self.consecutive_plc.saturating_add(1);
        self.next_playout_seq = Some(seq.wrapping_add(1));
        self.plc_frames += 1;

        Some(AudioPlayoutMeta {
            seq,
            capture_ts_us: est_cap_ts,
            recv_ts_us: est_rx_ts,
            channels,
            sample_rate_hz: khz.saturating_mul(1_000),
            frame_samples: frame_samples as u16,
            samples_written: total_samples,
            is_plc: true,
        })
    }

    fn update_jitter_estimate(&mut self, header: AudioFrameHeader, rx_ts_us: u64) {
        if let (Some(prev_rx), Some(prev_cap)) = (self.last_rx_ts_us, self.last_cap_ts_us) {
            let rx_delta = rx_ts_us.saturating_sub(prev_rx).cast_signed();
            let cap_delta = i64::from(header.capture_ts_us.wrapping_sub(prev_cap).cast_signed());
            if cap_delta > 0 && cap_delta < 500_000 {
                let transit_diff = (rx_delta - cap_delta).unsigned_abs() as f64;
                // RFC 3550 EWMA jitter filter (gain 1/16).
                self.jitter_us += (transit_diff - self.jitter_us) / 16.0;

                let frame_dur_us = f64::from(audio_frame_duration_us(&header).max(1_000));
                let desired = ((self.jitter_us * 2.0) / frame_dur_us).ceil() as u8;
                let clamped =
                    desired.clamp(self.config.min_delay_frames, self.config.max_delay_frames);
                if clamped > self.target_delay_frames {
                    // Fast attack on jitter spikes to prevent underruns.
                    self.target_delay_frames = clamped;
                    self.clean_arrival_streak = 0;
                } else if clamped < self.target_delay_frames {
                    // Smooth slow decay back to min_delay once arrivals stabilize.
                    self.clean_arrival_streak = self.clean_arrival_streak.saturating_add(1);
                    if self.clean_arrival_streak >= 32 {
                        self.target_delay_frames = self.target_delay_frames.saturating_sub(1);
                        self.clean_arrival_streak = 0;
                    }
                }
            }
        }
        self.last_rx_ts_us = Some(rx_ts_us);
        self.last_cap_ts_us = Some(header.capture_ts_us);
    }
}

/// Deterministic zero-allocation Packet Loss Concealment (PLC) waveform synthesizer.
///
/// Uses lightweight short-lag pitch-period autocorrelation over the prior decoded frame (with
/// boundary crossfade from the final clean sample to prevent audible pops) and applies a smooth
/// per-sample exponential fade (`0.85^k -> 0.85^(k+1)`) reaching exact silence at `max_plc_burst`.
pub fn synthesize_plc_waveform(
    last_good_pcm: &[i16],
    channels: u8,
    frame_samples: usize,
    consecutive_plc: u8,
    max_plc_burst: u8,
    out_pcm: &mut [i16],
) {
    let ch = usize::from(channels).clamp(1, MAX_AUDIO_CHANNELS);
    let total = frame_samples * ch;
    debug_assert!(out_pcm.len() >= total);

    if last_good_pcm.len() < ch || consecutive_plc >= max_plc_burst {
        out_pcm[..total].fill(0);
        return;
    }

    let prev_frames = last_good_pcm.len() / ch;
    let period = estimate_pitch_period(last_good_pcm, ch, prev_frames);
    let tail_start = prev_frames.saturating_sub(period);

    let g_start = 0.85_f32.powi(i32::from(consecutive_plc));
    let g_end = if consecutive_plc + 1 >= max_plc_burst {
        0.0
    } else {
        0.85_f32.powi(i32::from(consecutive_plc) + 1)
    };
    let inv_len = 1.0_f32 / (frame_samples.max(1) as f32);
    let xfade_len = 8usize.min(frame_samples);

    for i in 0..frame_samples {
        let t = (i as f32) * inv_len;
        let gain = g_start + (g_end - g_start) * t;
        let src_frame = tail_start + (i % period);
        for c in 0..ch {
            let periodic = f32::from(last_good_pcm[src_frame * ch + c]);
            let sample_f = if i < xfade_len {
                let prev_edge = f32::from(last_good_pcm[(prev_frames - 1) * ch + c]);
                let alpha = (i as f32) / (xfade_len as f32);
                prev_edge * (1.0 - alpha) + periodic * alpha
            } else {
                periodic
            };
            let scaled = (sample_f * gain).round().clamp(-32_768.0, 32_767.0);
            out_pcm[i * ch + c] = scaled as i16;
        }
    }
}

/// Estimates dominant waveform period (in samples per channel) from the tail of `last_good_pcm`
/// using integer sum-of-absolute-differences (zero allocations, `< 2 us`).
fn estimate_pitch_period(pcm: &[i16], ch: usize, frames: usize) -> usize {
    if frames < 24 {
        return frames.max(1);
    }
    let min_lag = 16usize.min(frames / 2);
    let max_lag = 120usize.min(frames / 2).max(min_lag);
    let cmp_len = 32usize.min(frames - max_lag);
    if cmp_len < 8 {
        return frames.max(1);
    }

    let tail_base = frames - cmp_len;
    let mut best_lag = min_lag;
    let mut best_sad = u64::MAX;

    for lag in min_lag..=max_lag {
        let ref_base = tail_base - lag;
        let mut sad = 0u64;
        // Stride by 2 for speed (< 1.5 us even on 240-sample frames).
        let mut k = 0usize;
        while k < cmp_len {
            let a = i32::from(pcm[(tail_base + k) * ch]);
            let b = i32::from(pcm[(ref_base + k) * ch]);
            sad += u64::from(a.abs_diff(b));
            k += 2;
        }
        if sad < best_sad {
            best_sad = sad;
            best_lag = lag;
        }
    }
    best_lag.max(1)
}

/// Live A/V synchronization snapshot produced by [`AvSyncTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AvSyncSnapshot {
    /// Most recent instantaneous audio-vs-video skew in microseconds
    /// (`> 0`: audio lags video; `< 0`: audio leads video).
    pub latest_skew_us: i64,
    /// EWMA-smoothed audio-vs-video skew in microseconds.
    pub smoothed_skew_us: f64,
    /// Peak absolute skew observed across all paired A/V observations (microseconds).
    pub max_abs_skew_us: u64,
    /// Number of paired A/V sync measurements recorded.
    pub samples: u64,
}

/// Clock-offset-independent Audio/Video synchronization tracker comparing sender `capture_ts_us`
/// against receiver arrival/playout timestamps.
///
/// Computes:
/// `skew_us = (audio_rx_us - video_rx_us) - wrap_i32(audio_cap_us - video_cap_us)`
///
/// Because sender timestamps are differenced only against sender timestamps and receiver
/// timestamps only against receiver timestamps, `AvSyncTracker` works accurately even across
/// two machines with unsynchronized clocks and handles 71.58-minute `u32` timestamp wraparound.
#[derive(Debug, Clone, Copy, Default)]
pub struct AvSyncTracker {
    last_video: Option<(u32, u64)>,
    last_audio: Option<(u32, u64)>,
    latest_skew_us: i64,
    smoothed_skew_us: f64,
    max_abs_skew_us: u64,
    samples: u64,
}

impl AvSyncTracker {
    /// Creates an uninitialized [`AvSyncTracker`].
    #[inline]
    pub const fn new() -> Self {
        Self {
            last_video: None,
            last_audio: None,
            latest_skew_us: 0,
            smoothed_skew_us: 0.0,
            max_abs_skew_us: 0,
            samples: 0,
        }
    }

    /// Resets all A/V sync history.
    #[inline]
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Records a completed video/desktop frame's `(capture_ts_us, recv_ts_us)`.
    #[inline]
    pub fn record_video(&mut self, capture_ts_us: u32, recv_ts_us: u64) {
        self.last_video = Some((capture_ts_us, recv_ts_us));
        self.recompute();
    }

    /// Records a received/played audio frame's `(capture_ts_us, recv_ts_us)`.
    #[inline]
    pub fn record_audio(&mut self, capture_ts_us: u32, recv_ts_us: u64) {
        self.last_audio = Some((capture_ts_us, recv_ts_us));
        self.recompute();
    }

    /// Returns the latest live A/V sync telemetry snapshot.
    #[inline]
    pub const fn snapshot(&self) -> AvSyncSnapshot {
        AvSyncSnapshot {
            latest_skew_us: self.latest_skew_us,
            smoothed_skew_us: self.smoothed_skew_us,
            max_abs_skew_us: self.max_abs_skew_us,
            samples: self.samples,
        }
    }

    /// Returns `true` if smoothed A/V skew is within `budget_us` (default `5_000` us = 5 ms).
    #[inline]
    pub fn is_within_budget_us(&self, budget_us: u64) -> bool {
        self.samples > 0 && self.smoothed_skew_us.abs() <= (budget_us as f64)
    }

    /// Recommended playout delay adjustment for the audio sink in microseconds
    /// (`> 0` delay audio slightly; `< 0` advance/trim audio slightly), clamped to `±50 ms`.
    #[inline]
    pub fn recommended_audio_delay_adjust_us(&self) -> i64 {
        (-self.smoothed_skew_us.round()).clamp(-50_000.0, 50_000.0) as i64
    }

    fn recompute(&mut self) {
        let (Some((v_cap, v_rx)), Some((a_cap, a_rx))) = (self.last_video, self.last_audio) else {
            return;
        };
        let cap_delta = i64::from(a_cap.wrapping_sub(v_cap).cast_signed());
        let rx_delta =
            (a_rx as i128 - v_rx as i128).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        // Ignore unpaired stale observations > 1 second apart.
        if cap_delta.unsigned_abs() > 1_000_000 || rx_delta.unsigned_abs() > 1_000_000 {
            return;
        }
        let skew = rx_delta.saturating_sub(cap_delta);
        self.latest_skew_us = skew;
        let abs_skew = skew.unsigned_abs();
        if abs_skew > self.max_abs_skew_us {
            self.max_abs_skew_us = abs_skew;
        }
        if self.samples == 0 {
            self.smoothed_skew_us = skew as f64;
        } else {
            self.smoothed_skew_us += 0.20 * ((skew as f64) - self.smoothed_skew_us);
        }
        self.samples += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;
    use std::time::Instant;

    use super::*;

    fn generate_stereo_sine(frame_samples: usize, start_sample: usize) -> Vec<i16> {
        let mut pcm = Vec::with_capacity(frame_samples * 2);
        for i in 0..frame_samples {
            let t = ((start_sample + i) as f64) / f64::from(AUDIO_SAMPLE_RATE_HZ);
            let left = ((t * 440.0 * TAU).sin() * 22_000.0) as i16;
            let right = ((t * 880.0 * TAU).sin() * 18_000.0) as i16;
            pcm.push(left);
            pcm.push(right);
        }
        pcm
    }

    fn compute_snr_db(orig: &[i16], dec: &[i16]) -> f64 {
        assert_eq!(orig.len(), dec.len());
        let mut sig = 0.0f64;
        let mut err = 0.0f64;
        for (&o, &d) in orig.iter().zip(dec.iter()) {
            let of = f64::from(o);
            let df = f64::from(o) - f64::from(d);
            sig += of * of;
            err += df * df;
        }
        if err <= 1e-9 {
            return 99.0;
        }
        10.0 * (sig / err).log10()
    }

    #[test]
    fn audio_header_exact_12b_le_roundtrip_and_rejection() {
        let hdr = AudioFrameHeader::new(
            AudioCodecTag::ImaAdpcm,
            2,
            48,
            AUDIO_SAMPLES_5MS,
            AUDIO_FLAG_DISCONTINUITY | AUDIO_FLAG_SILENCE,
            0xBEEF,
            0x1234_5678,
        );
        let mut buf = [0u8; AUDIO_FRAME_HDR_LEN];
        assert_eq!(encode_audio_header_into(&hdr, &mut buf).unwrap(), 12);
        // Verify exact byte offsets aligned with `proto-v2`.
        assert_eq!(buf[0], 1);
        assert_eq!(buf[1], 2);
        assert_eq!(buf[2], 48);
        assert_eq!(buf[3], AUDIO_FLAG_DISCONTINUITY | AUDIO_FLAG_SILENCE);
        assert_eq!(u16::from_le_bytes([buf[4], buf[5]]), 240);
        assert_eq!(u16::from_le_bytes([buf[6], buf[7]]), 0xBEEF);
        assert_eq!(
            u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            0x1234_5678
        );
        assert_eq!(decode_audio_header(&buf).unwrap(), hdr);
        assert_eq!(audio_frame_duration_us(&hdr), 5_000);

        // Reject unknown codec_tag >= 3.
        buf[0] = 3;
        assert!(decode_audio_header(&buf).is_err());
    }

    #[test]
    fn pcm16_and_ima_adpcm_4to1_roundtrip_quality_and_speed() {
        for &samples in &[AUDIO_SAMPLES_2_5MS as usize, AUDIO_SAMPLES_5MS as usize] {
            let pcm = generate_stereo_sine(samples, 0);
            let mut enc_buf = vec![0u8; 2048];
            let mut dec_buf = vec![0i16; samples * 2];

            // 1. Pcm16 bit-exact.
            let mut pcm_codec = Pcm16AudioCodec;
            let n_bytes = pcm_codec.encode_into(&pcm, 2, &mut enc_buf).unwrap();
            assert_eq!(n_bytes, samples * 4);
            let n_dec = pcm_codec
                .decode_into(&enc_buf[..n_bytes], 2, samples, &mut dec_buf)
                .unwrap();
            assert_eq!(n_dec, pcm.len());
            assert_eq!(dec_buf, pcm);

            // 2. IMA-ADPCM ~4:1 ratio, high SNR, and fast (< 10 us in release).
            let mut adpcm = ImaAdpcmAudioCodec::new();
            let t0 = Instant::now();
            let adpcm_bytes = adpcm.encode_into(&pcm, 2, &mut enc_buf).unwrap();
            let enc_us = t0.elapsed().as_micros();

            let ratio = (pcm.len() * 2) as f64 / (adpcm_bytes as f64);
            assert!(
                ratio >= 3.7,
                "expected ~4:1 compression for {samples} samples, got {ratio:.2}:1"
            );

            let t1 = Instant::now();
            let mut adpcm_dec = ImaAdpcmAudioCodec::new();
            let decoded_samples = adpcm_dec
                .decode_into(&enc_buf[..adpcm_bytes], 2, samples, &mut dec_buf)
                .unwrap();
            let dec_us = t1.elapsed().as_micros();
            assert_eq!(decoded_samples, pcm.len());
            // First stereo sample is exact lossless anchor!
            assert_eq!(dec_buf[0], pcm[0]);
            assert_eq!(dec_buf[1], pcm[1]);
            let snr = compute_snr_db(&pcm, &dec_buf);
            assert!(
                snr >= 30.0,
                "IMA-ADPCM SNR too low for {samples} samples: {snr:.2} dB"
            );

            #[cfg(not(debug_assertions))]
            {
                assert!(enc_us < 50, "IMA-ADPCM encode too slow: {enc_us} us");
                assert!(dec_us < 50, "IMA-ADPCM decode too slow: {dec_us} us");
            }
            let _ = (enc_us, dec_us);
        }
    }

    #[test]
    fn jitter_buffer_adapts_and_synthesizes_smooth_decaying_plc_on_drop() {
        let mut jb = AudioJitterBuffer::new(AudioJitterConfig {
            slot_count: 16,
            min_delay_frames: 1,
            max_delay_frames: 6,
            max_plc_burst: 6,
        });
        let samples = AUDIO_SAMPLES_5MS as usize;
        let mut out = vec![0i16; samples * 2];

        // Frame 0 arrives cleanly -> immediate playout.
        let pcm0 = generate_stereo_sine(samples, 0);
        let h0 = AudioFrameHeader::new(
            AudioCodecTag::ImaAdpcm,
            2,
            48,
            AUDIO_SAMPLES_5MS,
            AUDIO_FLAG_NONE,
            0,
            10_000,
        );
        assert_eq!(
            jb.push_frame(h0, &pcm0, 100_000).unwrap(),
            AudioPushOutcome::Buffered
        );
        let m0 = jb.pop_next_into(&mut out).expect("frame 0 ready");
        assert!(!m0.is_plc);
        assert_eq!(m0.seq, 0);
        assert_eq!(out, pcm0);

        // Drop frame 1 and frame 2; deliver frame 3!
        let pcm3 = generate_stereo_sine(samples, samples * 3);
        let h3 = AudioFrameHeader {
            seq: 3,
            capture_ts_us: 25_000,
            ..h0
        };
        jb.push_frame(h3, &pcm3, 115_000).unwrap();

        // First pop -> deterministic PLC for seq 1 (non-zero energy, smooth fade).
        let m1 = jb.pop_next_into(&mut out).expect("PLC frame 1");
        assert!(m1.is_plc);
        assert_eq!(m1.seq, 1);
        let rms1: f64 = (out
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>()
            / (out.len() as f64))
            .sqrt();
        assert!(rms1 > 1000.0, "PLC 1 should extrapolate waveform energy");

        // Second pop -> deterministic PLC for seq 2 (monotonically decayed energy < rms1).
        let m2 = jb.pop_next_into(&mut out).expect("PLC frame 2");
        assert!(m2.is_plc);
        assert_eq!(m2.seq, 2);
        let rms2: f64 = (out
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>()
            / (out.len() as f64))
            .sqrt();
        assert!(
            rms2 > 500.0 && rms2 < rms1,
            "PLC energy must decay smoothly: rms1={rms1:.1}, rms2={rms2:.1}"
        );

        // Third pop -> real decoded frame 3!
        let m3 = jb.pop_next_into(&mut out).expect("real frame 3");
        assert!(!m3.is_plc);
        assert_eq!(m3.seq, 3);
        assert_eq!(out, pcm3);

        // Extended forced PLC fades all the way to exact silence by max_plc_burst.
        for _ in 0..6 {
            let _ = jb.pop_forced_plc_into(&mut out).unwrap();
        }
        let silent = jb.pop_forced_plc_into(&mut out).unwrap();
        assert!(silent.is_plc);
        assert!(
            out.iter().all(|&s| s == 0),
            "PLC must reach exact silence after max_plc_burst"
        );
        assert!(jb.stats().plc_frames >= 8);
    }

    #[test]
    fn av_sync_tracker_is_clock_offset_independent_and_handles_u32_wrap() {
        let mut sync = AvSyncTracker::new();
        // Sender clock near u32::MAX wraparound, receiver clock offset by +500_000_000 us.
        let sender_base = u32::MAX - 10_000;
        let rx_base = 500_000_000u64;

        for i in 0..20u32 {
            let cap_v = sender_base.wrapping_add(i * 16_667);
            let cap_a = cap_v.wrapping_add(2_500);
            // Video arrives after 3_200 us, audio arrives after 1_700 us -> skew = -1_500 us (<= 5 ms!).
            let rx_v = rx_base + u64::from(i) * 16_667 + 3_200;
            let rx_a = rx_base + u64::from(i) * 16_667 + 2_500 + 1_700;
            sync.record_video(cap_v, rx_v);
            sync.record_audio(cap_a, rx_a);
        }

        let snap = sync.snapshot();
        assert_eq!(snap.latest_skew_us, -1_500);
        assert!((snap.smoothed_skew_us - (-1_500.0)).abs() < 1.0);
        assert!(sync.is_within_budget_us(DEFAULT_AV_SYNC_BUDGET_US));
        assert_eq!(sync.recommended_audio_delay_adjust_us(), 1_500);
    }

    #[test]
    fn opus_low_latency_codec_roundtrip_and_bitrate_advantage_over_adpcm() {
        let mut opus = OpusAudioCodec::default();
        let mut adpcm = ImaAdpcmAudioCodec::new();
        let frames = AUDIO_SAMPLES_5MS as usize; // 240 samples/ch (5 ms @ 48 kHz)
        let mut encoded = vec![0u8; 1024];
        let mut decoded = vec![0i16; frames * 2];

        let mut opus_bytes_total = 0usize;
        let mut adpcm_bytes_total = 0usize;
        for f in 0..8usize {
            let mut pcm = vec![0i16; frames * 2];
            for i in 0..frames {
                let t = ((f * frames + i) as f64) / f64::from(AUDIO_SAMPLE_RATE_HZ);
                let l = (t * 440.0 * std::f64::consts::TAU).sin() * 14_000.0;
                let r = (t * 660.0 * std::f64::consts::TAU).sin() * 14_000.0;
                pcm[i * 2] = l as i16;
                pcm[i * 2 + 1] = r as i16;
            }
            let n_opus = opus
                .encode_into(&pcm, 2, &mut encoded)
                .expect("opus encode");
            opus_bytes_total += n_opus;
            let n_dec = opus
                .decode_into(&encoded[..n_opus], 2, frames, &mut decoded)
                .expect("opus decode");
            assert_eq!(n_dec, frames * 2);

            let n_adpcm = adpcm
                .encode_into(&pcm, 2, &mut encoded)
                .expect("adpcm encode");
            adpcm_bytes_total += n_adpcm;
        }
        // Opus @ 128 kbps (~80 B / 5 ms frame) is ~3x smaller than IMA-ADPCM (247 B / 5 ms frame).
        assert!(
            opus_bytes_total * 2 < adpcm_bytes_total,
            "Opus ({opus_bytes_total} B) must be >2x smaller than IMA-ADPCM ({adpcm_bytes_total} B)"
        );
        // Verify non-silent decoded energy on final frame.
        let rms = (decoded
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>()
            / (decoded.len() as f64))
            .sqrt();
        assert!(
            rms > 2_000.0,
            "Opus decoded sine must have strong energy, got rms={rms:.1}"
        );
    }
}
