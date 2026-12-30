//! Verifies zero steady-state heap allocations on the `unbezel-stream-hybrid`
//! encode + decode hot paths (static idle, scrolling, typing, and predictive YCoCg-R).

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use unbezel_stream_hybrid::codec::CodecModePreference;
use unbezel_stream_hybrid::compositor::Compositor;
use unbezel_stream_hybrid::history::{SenderTileHistoryCache, TILE_HISTORY_SLOTS};
use unbezel_stream_hybrid::tile::{PixelFormat, Rect};
use unbezel_stream_hybrid::workload::DesktopScene;
use unbezel_stream_hybrid::{HybridConfig, HybridEncoder, apply_frame_plan};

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

#[test]
fn zero_alloc_steady_state_hot_path_with_positive_canary() {
    // Positive canary proving the counting allocator observes real heap allocations.
    let (canary_allocs, canary_bytes) = measure_allocs(|| {
        let mut v: Vec<u8> = Vec::with_capacity(64);
        v.push(42);
        black_box(&v);
    });
    assert!(
        canary_allocs >= 1 && canary_bytes >= 64,
        "allocator canary failed: allocs={canary_allocs} bytes={canary_bytes}"
    );

    let w = 1920u32;
    let h = 1080u32;
    let fmt = PixelFormat::Bgra8;

    // Pre-render a small ring of 1080p frames outside the measurement window so scene
    // rendering allocations (e.g. line-number formatting) are excluded from codec hot path.
    let mut scenes: Vec<DesktopScene> = Vec::with_capacity(12);
    for step in 0..12u32 {
        let mut s = DesktopScene::new(w, h, fmt);
        s.render_ide(step * 4, 0, false, None, None);
        scenes.push(s);
    }

    // A frame may replace every slot multiple times before video fallback.
    let mut history = SenderTileHistoryCache::default().clone();
    let rollback = measure_allocs(|| {
        history.begin_frame();
        for i in 0..TILE_HISTORY_SLOTS * 3 {
            let slot = (i % TILE_HISTORY_SLOTS) as u16;
            assert!(history.commit_insert(slot, i as u64, 1, 64, 64));
        }
        history.rollback_frame();
    });
    assert_eq!(rollback, (0, 0));
    assert_eq!(history.inserts(), 0);

    // 1. Auto mode (Static Idle + Scroll BlitOp + Palette/Solid DamageTile + Compositor decode).
    let mut encoder = HybridEncoder::new(w, h, fmt, HybridConfig::default()).unwrap();
    let mut compositor = Compositor::new(w, h, fmt).unwrap();

    // Warmup keyframe + 1st delta frame.
    let p0 = encoder.encode_frame(scenes[0].view(), &[]).unwrap();
    apply_frame_plan(&mut compositor, p0).unwrap();
    let p1 = encoder.encode_frame(scenes[1].view(), &[]).unwrap();
    apply_frame_plan(&mut compositor, p1).unwrap();

    // Measure 10 steady-state scrolling frames + 5 static idle frames (encode + decode).
    let (auto_allocs, auto_bytes) = measure_allocs(|| {
        for scene in &scenes[2..12] {
            let plan = encoder.encode_frame(black_box(scene.view()), &[]).unwrap();
            let _ = black_box(plan.wire_bytes());
            apply_frame_plan(&mut compositor, black_box(plan)).unwrap();
        }
        // 5 consecutive static idle frames.
        for _ in 0..5 {
            let plan = encoder
                .encode_frame(black_box(scenes[11].view()), &[])
                .unwrap();
            assert!(plan.is_idle());
            apply_frame_plan(&mut compositor, black_box(plan)).unwrap();
        }
    });
    assert_eq!(compositor.pixel_diff_count(scenes[11].pixels()), 0);
    assert_eq!(
        (auto_allocs, auto_bytes),
        (0, 0),
        "Auto steady-state hot path allocated: allocs={auto_allocs} bytes={auto_bytes}"
    );

    // 2. ForcePredictiveYCoCgR mode (planar Y/Co/Cg/A + Paeth/Up/Left + RLE/LZ + Compositor decode).
    let (pred_allocs, pred_bytes) = assert_predictive_zero_alloc(w, h, fmt, &scenes);

    // 3. Partial dirty-rect encode path (sparse typing/edit rects -> zero steady-state allocs).
    let (dirty_allocs, dirty_bytes) =
        assert_dirty_rect_partial_zero_alloc(w, h, fmt, scenes[0].pixels());

    println!(
        "[unbezel-stream-hybrid zero_alloc] canary=({canary_allocs} allocs, {canary_bytes} B) | \
         auto_scroll+idle=({auto_allocs} allocs, {auto_bytes} B) | \
         predictive_ycocg_r=({pred_allocs} allocs, {pred_bytes} B) | \
         dirty_rect_partial=({dirty_allocs} allocs, {dirty_bytes} B)"
    );
}

fn assert_predictive_zero_alloc(
    w: u32,
    h: u32,
    fmt: PixelFormat,
    scenes: &[DesktopScene],
) -> (usize, usize) {
    let mut enc_pred = HybridEncoder::new(
        w,
        h,
        fmt,
        HybridConfig {
            codec_mode: CodecModePreference::ForcePredictiveYCoCgR,
            ..HybridConfig::default()
        },
    )
    .unwrap();
    let mut comp_pred = Compositor::new(w, h, fmt).unwrap();

    let p0 = enc_pred
        .encode_frame_with_prev(None, scenes[0].view(), &[])
        .unwrap();
    apply_frame_plan(&mut comp_pred, p0).unwrap();
    let p1 = enc_pred
        .encode_frame_with_prev(Some(scenes[0].view()), scenes[1].view(), &[])
        .unwrap();
    apply_frame_plan(&mut comp_pred, p1).unwrap();

    let (pred_allocs, pred_bytes) = measure_allocs(|| {
        for i in 2..12 {
            let plan = enc_pred
                .encode_frame_with_prev(
                    Some(black_box(scenes[i - 1].view())),
                    black_box(scenes[i].view()),
                    &[],
                )
                .unwrap();
            let _ = black_box(plan.wire_bytes());
            apply_frame_plan(&mut comp_pred, black_box(plan)).unwrap();
        }
    });
    assert_eq!(comp_pred.pixel_diff_count(scenes[11].pixels()), 0);
    assert_eq!(
        (pred_allocs, pred_bytes),
        (0, 0),
        "PredictiveYCoCgR steady-state hot path allocated: allocs={pred_allocs} bytes={pred_bytes}"
    );
    (pred_allocs, pred_bytes)
}

fn assert_dirty_rect_partial_zero_alloc(
    w: u32,
    h: u32,
    fmt: PixelFormat,
    base_pixels: &[u8],
) -> (usize, usize) {
    let mut enc_dirty = HybridEncoder::new(w, h, fmt, HybridConfig::default()).unwrap();
    let mut comp_dirty = Compositor::new(w, h, fmt).unwrap();
    let mut edit_buf = base_pixels.to_vec();
    let p0 = enc_dirty
        .encode_frame(
            unbezel_stream_hybrid::tile::FrameView::new(&edit_buf, w, h, fmt).unwrap(),
            &[],
        )
        .unwrap();
    apply_frame_plan(&mut comp_dirty, p0).unwrap();

    let dirty_rect = Rect::new(128, 128, 64, 32);
    // Warm up one dirty edit so tile arena capacity is settled.
    edit_buf[((128 * w + 128) * 4) as usize] ^= 0x55;
    let p1 = enc_dirty
        .encode_frame_with_dirty_rects(
            unbezel_stream_hybrid::tile::FrameView::new(&edit_buf, w, h, fmt).unwrap(),
            &[],
            &[dirty_rect],
        )
        .unwrap();
    apply_frame_plan(&mut comp_dirty, p1).unwrap();

    let (dirty_allocs, dirty_bytes) = measure_allocs(|| {
        for step in 0u8..16 {
            let off = ((132 * w + 132 + u32::from(step)) * 4) as usize;
            edit_buf[off] = step.wrapping_mul(17);
            edit_buf[off + 1] = step.wrapping_mul(31);
            let view = unbezel_stream_hybrid::tile::FrameView::new(&edit_buf, w, h, fmt).unwrap();
            let plan = enc_dirty
                .encode_frame_with_dirty_rects(black_box(view), &[], &[dirty_rect])
                .unwrap();
            let _ = black_box(plan.wire_bytes());
            apply_frame_plan(&mut comp_dirty, black_box(plan)).unwrap();
        }
    });
    assert_eq!(comp_dirty.pixel_diff_count(&edit_buf), 0);
    assert_eq!(
        (dirty_allocs, dirty_bytes),
        (0, 0),
        "dirty-rect partial encode hot path allocated: allocs={dirty_allocs} bytes={dirty_bytes}"
    );
    (dirty_allocs, dirty_bytes)
}
