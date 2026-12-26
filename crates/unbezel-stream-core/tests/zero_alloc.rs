//! Strict zero-allocation verification gate for every steady-state hot path in
//! `unbezel-stream-core`.
//!
//! Installs a thread-isolated passthrough `GlobalAlloc` counter (only inside
//! this integration test binary; the library crate itself enforces
//! `#![forbid(unsafe_code)]`) and asserts literally `0` heap allocations and
//! `0` bytes allocated during steady-state FEC encode/decode, reassembly,
//! congestion control, pacing, LTR state transitions, and `VSync` PLL updates.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use unbezel_stream_core::{
    CcFeedback, DecoderFeedback, FLAG_END_OF_FRAME, FLAG_END_OF_SLICE, FecDecoder, FecEncoder,
    FrameRingReassembler, IngestEvent, LtrConfig, LtrController, PacketMeta, ReassemblerConfig,
    SlicePacer, UspCc, UspCcConfig, VsyncPll, VsyncPllConfig, VsyncPllSample,
};

static ANY_TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static MEASURE_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static TRACK_THIS_THREAD: Cell<bool> = const { Cell::new(false) };
}

struct CountingAlloc;

#[allow(unsafe_code)]
// SAFETY: Transparent passthrough to `std::alloc::System`; atomics and TLS touch no heap.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ANY_TRACKING.load(Ordering::Relaxed)
            && TRACK_THIS_THREAD.try_with(Cell::get).unwrap_or(false)
        {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: Delegates directly to `System::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Delegates directly to `System::dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if ANY_TRACKING.load(Ordering::Relaxed)
            && TRACK_THIS_THREAD.try_with(Cell::get).unwrap_or(false)
        {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: Delegates directly to `System::alloc_zeroed`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ANY_TRACKING.load(Ordering::Relaxed)
            && TRACK_THIS_THREAD.try_with(Cell::get).unwrap_or(false)
        {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        // SAFETY: Delegates directly to `System::realloc`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    let _guard = MEASURE_LOCK.lock().expect("measure lock poisoned");
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);

    TRACK_THIS_THREAD.with(|c| c.set(true));
    ANY_TRACKING.store(true, Ordering::SeqCst);

    let res = f();

    ANY_TRACKING.store(false, Ordering::SeqCst);
    TRACK_THIS_THREAD.with(|c| c.set(false));

    (
        res,
        ALLOC_COUNT.load(Ordering::SeqCst),
        ALLOC_BYTES.load(Ordering::SeqCst),
    )
}

#[test]
fn zero_alloc_canary_detects_real_heap_allocation() {
    let (v, allocs, bytes) = measure_allocs(|| {
        let mut buf = Vec::<u8>::with_capacity(128);
        buf.push(0x42);
        std::hint::black_box(buf)
    });
    assert_eq!(v.len(), 1);
    assert!(
        allocs >= 1 && bytes >= 128,
        "CountingAlloc canary failed to observe heap allocation: allocs={allocs}, bytes={bytes}"
    );
}

#[test]
fn zero_alloc_steady_state_fec_encode_and_decode() {
    let k = 16usize;
    let m = 8usize;
    let sym_len = 1200usize;
    let stride = 1216usize;

    let mut enc = FecEncoder::new(k, m).unwrap();
    let mut dec = FecDecoder::new(k, m, stride).unwrap();

    let original: Vec<Vec<u8>> = (0..k)
        .map(|j| {
            (0..sym_len)
                .map(|i| ((i * 13 + j * 37) & 0xFF) as u8)
                .collect()
        })
        .collect();
    let mut work_data = original.clone();
    let mut parity = vec![vec![0u8; sym_len]; m];
    let mut data_present = vec![true; k];
    let parity_present = vec![true; m];

    let mut flat = vec![0u8; (k + m) * stride];
    for (j, sym) in original.iter().enumerate() {
        flat[j * stride..j * stride + sym_len].copy_from_slice(sym);
    }
    let mut flat_present = vec![true; k + m];

    let ((), allocs, bytes) = measure_allocs(|| {
        for round in 0..200 {
            enc.encode_parity(&original, &mut parity).unwrap();

            // Alternate 1-erasure fast path and 6-erasure multi-symbol matrix inversion path.
            data_present.fill(true);
            let erasures: &[usize] = if round % 2 == 0 {
                &[5]
            } else {
                &[0, 3, 6, 9, 12, 15]
            };
            for &e in erasures {
                work_data[e].fill(0);
                data_present[e] = false;
            }
            let rec = dec
                .recover_missing(&mut work_data, &mut data_present, &parity, &parity_present)
                .unwrap();
            assert_eq!(rec, erasures.len());

            // Also verify contiguous flat-buffer encode & decode.
            let (fd, fp) = flat.split_at_mut(k * stride);
            enc.encode_parity_contiguous(fd, fp, k, m, sym_len, stride)
                .unwrap();
            flat_present.fill(true);
            for &e in erasures {
                flat[e * stride..e * stride + sym_len].fill(0);
                flat_present[e] = false;
            }
            let rec_flat = dec
                .recover_missing_contiguous(&mut flat, k, m, sym_len, stride, &mut flat_present)
                .unwrap();
            assert_eq!(rec_flat, erasures.len());
        }
    });

    assert_eq!(
        (allocs, bytes),
        (0, 0),
        "steady-state FEC encode/decode must perform 0 allocations (got {allocs} allocs, {bytes} bytes)"
    );
    assert_eq!(work_data, original);
}

#[test]
#[allow(clippy::too_many_lines)]
fn zero_alloc_steady_state_reassembler_cc_pacer_ltr_pll() {
    let k = 16usize;
    let m = 4usize;
    let sym_len = 1200usize;

    let mut enc = FecEncoder::new(k, m).unwrap();
    let mut reasm = FrameRingReassembler::new(ReassemblerConfig {
        slot_count: 8,
        max_data_k: k,
        max_parity_m: m,
        max_symbol_bytes: sym_len,
    })
    .unwrap();
    let mut cc = UspCc::new(UspCcConfig::default());
    let mut tx_cc = UspCc::new(UspCcConfig::default());
    let mut pacer = SlicePacer::new(50_000_000, 4_000, 1200);
    let mut ltr = LtrController::new(LtrConfig::default());
    let mut pll = VsyncPll::new(VsyncPllConfig::for_refresh_hz(60.0));

    let data: Vec<Vec<u8>> = (0..k)
        .map(|j| {
            (0..sym_len)
                .map(|i| ((i * 7 + j * 23) & 0xFF) as u8)
                .collect()
        })
        .collect();
    let mut parity = vec![vec![0u8; sym_len]; m];
    enc.encode_parity(&data, &mut parity).unwrap();

    let mut pacing_times = [0u64; 20];
    let mut out_frame = vec![0u8; k * sym_len];
    let mut seq = 0u16;

    let (frames_completed, allocs, bytes) = measure_allocs(|| {
        let mut completed = 0u32;
        for fid in 0u32..500 {
            let base_ts = u64::from(fid) * 16_667;
            let _dir = ltr.on_encode_frame(fid, base_ts, false);
            let _fec = cc.recommend_fec(k as u8);
            let _cnt = pacer.schedule_slice_burst(base_ts, k + m, sym_len, &mut pacing_times);

            // Drop 2 data symbols on odd frames to exercise 0-RTT FEC inside ingest_packet!
            let drop_two = fid % 2 == 1;
            for sym_idx in 0..(k + m) {
                if drop_two && (sym_idx == 2 || sym_idx == 11) {
                    seq = seq.wrapping_add(1);
                    continue;
                }
                let payload = if sym_idx < k {
                    &data[sym_idx]
                } else {
                    &parity[sym_idx - k]
                };
                let slice_id = if sym_idx < k { (sym_idx / 4) as u8 } else { 0 };
                let mut flags = 0;
                if sym_idx < k && (sym_idx % 4 == 3) {
                    flags |= FLAG_END_OF_SLICE;
                }
                if sym_idx + 1 == k {
                    flags |= FLAG_END_OF_FRAME;
                }
                let meta = PacketMeta {
                    frame_id: fid,
                    slice_id,
                    sym_idx: sym_idx as u8,
                    data_k: k as u8,
                    parity_m: m as u8,
                    packet_seq: seq,
                    capture_ts_us: pacing_times[sym_idx] as u32,
                    flags,
                };
                seq = seq.wrapping_add(1);

                let rx_ts = pacing_times[sym_idx] + 1_200;
                cc.on_packet_received(meta, rx_ts, payload.len());
                let ev = reasm.ingest_packet(meta, payload, rx_ts).unwrap();
                if let IngestEvent::FrameReady(done) = ev {
                    let n = reasm
                        .copy_frame_into(done.slot_idx, &mut out_frame)
                        .unwrap();
                    assert_eq!(n, k * sym_len);
                    completed += 1;
                }
            }

            let fb = cc.build_feedback(base_ts + 4_000);
            tx_cc.on_feedback(CcFeedback {
                recv_ts_us: fb.recv_ts_us,
                queue_delay_us: fb.queue_delay_us,
                delay_gradient: fb.delay_gradient,
                delivery_rate_bps: fb.delivery_rate_bps,
                loss_rate: fb.loss_rate,
                recent_max_burst: fb.recent_max_burst,
            });
            let _tx_fec = tx_cc.recommend_fec(k as u8);
            ltr.on_decoder_feedback(
                DecoderFeedback {
                    last_good_frame_id: fid,
                    acked_ltr_frame_id: Some(fid),
                    unrecoverable_frame_id: None,
                    decoder_reset: false,
                },
                base_ts + 5_000,
            );
            let _snap = pll.update(VsyncPllSample {
                decode_done_ts_us: base_ts + 4_500,
                vblank_ts_us: base_ts + 5_000,
            });
        }
        completed
    });

    assert_eq!(frames_completed, 500);
    assert_eq!(
        (allocs, bytes),
        (0, 0),
        "steady-state reassembler+CC+pacer+LTR+PLL must perform 0 allocations (got {allocs} allocs, {bytes} bytes)"
    );
}
