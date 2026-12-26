//! Verifies zero steady-state heap allocations and `< 10 us` audio codec speed on all new
//! USP v2 hot paths inside `unbezel-stream` (Audio 12B header + IMA-ADPCM + `Pcm16` + `JitterBuffer`
//! + PLC + `AvSyncTracker`, Cursor 16B Move + 20B Shape RLE + LRU cache, and Annex-B IDR splitter).

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::f64::consts::TAU;
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use unbezel_stream::packetizer::split_annexb_into_blocks;
use unbezel_stream::{
    AUDIO_FLAG_NONE, AUDIO_FRAME_HDR_LEN, AUDIO_SAMPLE_RATE_HZ, AUDIO_SAMPLE_RATE_KHZ,
    AUDIO_SAMPLES_2_5MS, AUDIO_SAMPLES_5MS, AudioCodec, AudioCodecTag, AudioFrameHeader,
    AudioJitterBuffer, AudioJitterConfig, AvSyncTracker, CURSOR_MOVE_LEN, CursorSenderCache,
    ImaAdpcmAudioCodec, Pcm16AudioCodec, compress_cursor_bgra_into, decode_audio_header,
    decode_cursor_packet, decompress_cursor_bgra_into, encode_audio_header_into,
    encode_cursor_move_into, synthesize_plc_waveform,
};

struct CountingAlloc;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: Delegates directly to the system allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Delegates directly to the system allocator.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        // SAFETY: Delegates directly to the system allocator.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure_allocs<F: FnOnce()>(f: F) -> (usize, usize) {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);
    f();
    TRACKING.store(false, Ordering::SeqCst);
    (
        ALLOC_COUNT.load(Ordering::SeqCst),
        ALLOC_BYTES.load(Ordering::SeqCst),
    )
}

#[allow(clippy::too_many_lines)]
#[test]
fn zero_alloc_audio_cursor_and_annexb_hot_paths_with_canary() {
    // Positive canary proving the counting allocator observes genuine heap allocations.
    let (canary_allocs, canary_bytes) = measure_allocs(|| {
        let mut v: Vec<u8> = Vec::with_capacity(64);
        v.push(7);
        black_box(&v);
    });
    assert!(canary_allocs >= 1 && canary_bytes >= 64);

    // Pre-allocate all steady-state audio, cursor, and Annex-B buffers outside measurement window.
    let samples_5ms = AUDIO_SAMPLES_5MS as usize;
    let samples_2_5ms = AUDIO_SAMPLES_2_5MS as usize;
    let mut pcm_5ms = vec![0i16; samples_5ms * 2];
    for i in 0..samples_5ms {
        let t = (i as f64) / f64::from(AUDIO_SAMPLE_RATE_HZ);
        pcm_5ms[i * 2] = ((t * 440.0 * TAU).sin() * 20_000.0) as i16;
        pcm_5ms[i * 2 + 1] = ((t * 880.0 * TAU).sin() * 16_000.0) as i16;
    }
    let pcm_2_5ms = &pcm_5ms[..samples_2_5ms * 2];

    let mut adpcm_enc = ImaAdpcmAudioCodec::new();
    let mut adpcm_dec = ImaAdpcmAudioCodec::new();
    let mut pcm_codec = Pcm16AudioCodec;
    let mut wire_buf = [0u8; 1024];
    let mut dec_pcm = [0i16; 480];
    let mut plc_pcm = [0i16; 480];
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    let mut av_sync = AvSyncTracker::new();

    let mut cursor_move_buf = [0u8; CURSOR_MOVE_LEN];
    let mut cursor_cache = CursorSenderCache::new(32);
    let mut cursor_pixels = vec![0u8; 32 * 32 * 4];
    for i in 0..256 {
        cursor_pixels[i * 4..i * 4 + 4].copy_from_slice(&[255, 255, 255, 255]);
    }
    let mut cursor_rle = Vec::with_capacity(4096);
    let mut cursor_restored = Vec::with_capacity(4096);
    // Warm up cursor vectors once so capacity is settled.
    compress_cursor_bgra_into(&cursor_pixels, &mut cursor_rle).unwrap();
    decompress_cursor_bgra_into(&cursor_rle, 32, 32, &mut cursor_restored).unwrap();

    let mut big_annexb = vec![0x7Au8; 400_000];
    big_annexb[0..4].copy_from_slice(&[0, 0, 0, 1]);
    big_annexb[150_000..150_004].copy_from_slice(&[0, 0, 0, 1]);
    let mut block_ranges: Vec<(usize, usize)> = Vec::with_capacity(8);

    // 1. Measure zero allocations across Audio (2.5ms & 5ms IMA-ADPCM + Pcm16 + Jitter + PLC + AvSync).
    let t_audio = Instant::now();
    let audio_iters = 200u16;
    let (audio_allocs, audio_bytes) = measure_allocs(|| {
        for i in 0..audio_iters {
            let (pcm_in, frame_samples) = if i % 2 == 0 {
                (pcm_5ms.as_slice(), AUDIO_SAMPLES_5MS)
            } else {
                (pcm_2_5ms, AUDIO_SAMPLES_2_5MS)
            };
            let hdr = AudioFrameHeader {
                codec_tag: AudioCodecTag::ImaAdpcm,
                channels: 2,
                sample_rate_khz: AUDIO_SAMPLE_RATE_KHZ,
                flags: AUDIO_FLAG_NONE,
                frame_samples,
                seq: i,
                capture_ts_us: u32::from(i) * 5_000,
            };
            let _ = encode_audio_header_into(&hdr, &mut wire_buf).unwrap();
            let n = adpcm_enc
                .encode_into(black_box(pcm_in), 2, &mut wire_buf[AUDIO_FRAME_HDR_LEN..])
                .unwrap();
            let dec_hdr = decode_audio_header(&wire_buf[..AUDIO_FRAME_HDR_LEN]).unwrap();
            let d = adpcm_dec
                .decode_into(
                    &wire_buf[AUDIO_FRAME_HDR_LEN..AUDIO_FRAME_HDR_LEN + n],
                    dec_hdr.channels,
                    usize::from(dec_hdr.frame_samples),
                    &mut dec_pcm,
                )
                .unwrap();
            let _ = jb
                .push_frame(dec_hdr, &dec_pcm[..d], u64::from(i) * 5_000 + 500)
                .unwrap();
            let _ = black_box(jb.pop_next_into(&mut plc_pcm));
            av_sync.record_video(u32::from(i) * 5_000, u64::from(i) * 5_000 + 1_200);
            av_sync.record_audio(u32::from(i) * 5_000, u64::from(i) * 5_000 + 500);
        }
        // Also verify Pcm16 & PLC synthesis are 0-alloc.
        let n_pcm = pcm_codec.encode_into(&pcm_5ms, 2, &mut wire_buf).unwrap();
        let _ = pcm_codec
            .decode_into(&wire_buf[..n_pcm], 2, samples_5ms, &mut dec_pcm)
            .unwrap();
        synthesize_plc_waveform(&dec_pcm, 2, samples_5ms, 0, 8, &mut plc_pcm);
        black_box(&plc_pcm);
    });
    let avg_audio_pair_us = (t_audio.elapsed().as_nanos() as f64) / f64::from(audio_iters) / 1000.0;

    // 2. Measure zero allocations across Cursor Move (16B) + Shape RLE + LRU cache + Annex-B split.
    let (cursor_split_allocs, cursor_split_bytes) = measure_allocs(|| {
        for i in 0..200i16 {
            let sid = u64::from((i as u16) % 16) + 1;
            let _ = cursor_cache.check_or_insert(sid);
            let _ = encode_cursor_move_into(i * 4, i * 2, true, sid, &mut cursor_move_buf).unwrap();
            let _ = black_box(decode_cursor_packet(&cursor_move_buf).unwrap());
        }
        for _ in 0..20 {
            let _ = compress_cursor_bgra_into(&cursor_pixels, &mut cursor_rle).unwrap();
            decompress_cursor_bgra_into(&cursor_rle, 32, 32, &mut cursor_restored).unwrap();
            split_annexb_into_blocks(&big_annexb, 181_504, &mut block_ranges).unwrap();
            black_box(&block_ranges);
        }
    });

    println!(
        "[unbezel-stream zero_alloc] canary=({canary_allocs} allocs, {canary_bytes} B) | \
         audio_track=({audio_allocs} allocs, {audio_bytes} B, avg enc+dec+jb={avg_audio_pair_us:.2} us/frame) | \
         cursor+annexb=({cursor_split_allocs} allocs, {cursor_split_bytes} B)"
    );

    assert_eq!(
        (audio_allocs, audio_bytes),
        (0, 0),
        "audio hot path allocated: allocs={audio_allocs} bytes={audio_bytes}"
    );
    assert_eq!(
        (cursor_split_allocs, cursor_split_bytes),
        (0, 0),
        "cursor / Annex-B splitter hot path allocated: allocs={cursor_split_allocs} bytes={cursor_split_bytes}"
    );

    #[cfg(not(debug_assertions))]
    assert!(
        avg_audio_pair_us < 10.0,
        "expected < 10 us IMA-ADPCM encode+decode+jitter per frame in release, got {avg_audio_pair_us:.2} us"
    );
}
