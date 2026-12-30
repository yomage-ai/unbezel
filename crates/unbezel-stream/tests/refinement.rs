//! Replay formal/usp/{TileHistory,Settle}.tla against real tile bytes.
#[path = "refinement/history.rs"]
mod history;
#[path = "refinement/routing.rs"]
mod routing;

use unbezel_stream_hybrid::{
    FramePlan, HybridConfig, HybridEncoder, apply_frame_plan,
    classifier::ClassifierConfig,
    compositor::Compositor,
    scroll::MoveRect,
    tile::{FrameView, PixelFormat, Rect},
};

const WIDTH: u32 = 128;
const HEIGHT: u32 = 64;
const ROW: usize = WIDTH as usize * 4;
const LEFT: Rect = Rect::new(0, 0, 64, 64);
const BOTH: Rect = Rect::new(0, 0, WIDTH, HEIGHT);
const FORMAT: PixelFormat = PixelFormat::Bgra8;

fn ops(path: u32) -> Vec<u8> {
    path.to_string().bytes().map(|b| b - b'0').collect()
}

fn view(pixels: &[u8]) -> FrameView<'_> {
    FrameView::new(pixels, WIDTH, HEIGHT, FORMAT).unwrap()
}

fn config() -> HybridConfig {
    HybridConfig {
        enable_scroll_detection: false,
        classifier: ClassifierConfig {
            settle_delay_frames: 2,
            max_settle_tiles_per_frame: 1,
            defer_settle_during_motion: true,
            max_concurrent_settle_dirty_tiles: 1,
            ..ClassifierConfig::default()
        },
        tile_history_arena_bytes: 65_536,
        ..HybridConfig::default()
    }
}

fn scene() -> Vec<u8> {
    let mut pixels = [19, 37, 59, 255].repeat(WIDTH as usize * HEIGHT as usize);
    for row in pixels.as_chunks_mut::<ROW>().0 {
        row[ROW / 2..].fill(111);
    }
    pixels
}

// One bit per tile. Compare every row, including pixels outside the edit.
fn differences(source: &[u8], actual: &[u8]) -> u32 {
    source
        .as_chunks::<ROW>()
        .0
        .iter()
        .zip(actual.as_chunks::<ROW>().0)
        .fold(0, |mask, (a, b)| {
            mask | u32::from(a[..ROW / 2] != b[..ROW / 2])
                | (u32::from(a[ROW / 2..] != b[ROW / 2..]) << 1)
        })
}

fn settle([path, pending, lossy, repair, blit]: [u32; 5]) {
    let mut source = scene();
    let mut tx = HybridEncoder::new(WIDTH, HEIGHT, FORMAT, config()).unwrap();
    let mut rx = Compositor::with_history_arena(WIDTH, HEIGHT, FORMAT, 65_536).unwrap();
    apply_frame_plan(&mut rx, tx.encode_frame(view(&source), &[]).unwrap()).unwrap();
    let mut emitted = (0, 0);
    for op in ops(path) {
        emitted = (0, 0);
        match op {
            1 | 5 | 8 => {
                let rect = if op == 5 { LEFT } else { BOTH };
                if op == 5 {
                    tx.mark_rect_for_settle(rect);
                } else {
                    tx.mark_video_fallback_for_settle();
                }
                rx.apply_raw_rect(rect, &vec![177; source.len()], ROW)
                    .unwrap();
            }
            2 | 3 | 4 | 6 => {
                let hints = [MoveRect::new(0, 0, 64, 0, 64, 64)];
                if op == 4 {
                    for row in source.as_chunks_mut::<ROW>().0 {
                        row.copy_within(..ROW / 2, ROW / 2);
                    }
                } else if op != 6 {
                    source[usize::from(op - 2) * ROW / 2] ^= 1;
                }
                let plan = tx
                    .encode_frame(view(&source), if op == 4 { &hints } else { &[] })
                    .unwrap();
                if let FramePlan::Update(u) = plan {
                    assert!(u.video_regions().is_empty());
                    assert!(u.settle_refine_count() <= 1);
                    emitted.1 = u.blits().len() as u32;
                    for (header, _, refine) in u.damage_tiles() {
                        if refine {
                            assert_eq!((header.width, header.height), (64, 64));
                            emitted.0 |= if header.x == 0 { 1 } else { 2 };
                        }
                    }
                }
                apply_frame_plan(&mut rx, plan).unwrap();
            }
            7 | 9 => {}
            _ => unreachable!(),
        }
    }
    assert_eq!(
        differences(&source, rx.framebuffer()),
        lossy,
        "incorrect pixels after {path}"
    );
    assert_eq!(emitted, (repair, blit), "staged operations after {path}");
    assert_eq!(
        tx.has_pending_settle(),
        pending != 0,
        "pending after {path}"
    );
    // Drain even paths ending mid-motion and verify 4:4:4 convergence and silence.
    for _ in 0..3 {
        let plan = tx.encode_frame(view(&source), &[]).unwrap();
        apply_frame_plan(&mut rx, plan).unwrap();
    }
    assert_eq!(
        rx.pixel_diff_count(&source),
        0,
        "permanent damage after {path}"
    );
    assert!(!tx.has_pending_settle());
    assert!(tx.encode_frame(view(&source), &[]).unwrap().is_idle());
}

#[test]
fn one_pixel_edit_after_video_repairs_the_whole_dirty_tile() {
    settle([12, 2, 2, 0, 0]);
}

#[test]
fn a_move_cannot_spread_lossy_pixels_to_a_clean_tile() {
    settle([54, 1, 1, 0, 0]);
}

#[test]
fn a_move_hint_lasts_one_frame_when_auto_detection_is_off() {
    settle([42, 0, 0, 0, 0]);
    settle([422, 0, 0, 0, 0]);
}

#[test]
fn idle_repairs_one_tile_at_a_time_after_the_delay() {
    settle([16, 3, 3, 0, 0]);
    settle([166, 2, 2, 1, 0]);
    settle([1666, 0, 0, 2, 0]);
}

#[test]
fn continuous_sparse_typing_repairs_stationary_lossy_tiles_without_idle() {
    // Full video marks both tiles lossy; typing on the left tile twice repairs the left tile
    // immediately and advances + emits SettleRefine on the stationary right tile without needing
    // a pause in typing.
    settle([122, 0, 0, 2, 0]);
    settle([162, 0, 0, 2, 0]);
}

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC transition tables"]
fn tlc_refinement() {
    let dir = std::path::PathBuf::from(std::env::var_os("USP_TILE_DIR").unwrap());
    for model in ["TileHistory", "Settle"] {
        let table = std::fs::read_to_string(dir.join(format!("{model}.txt"))).unwrap();
        for row in table.lines() {
            let fields: Vec<u32> = row.split(',').map(|v| v.parse().unwrap()).collect();
            if model == "TileHistory" {
                history::replay(fields.try_into().unwrap());
            } else {
                let row = fields.try_into().unwrap();
                settle(row);
                if row[0] == 8 {
                    routing::full_video(row);
                }
            }
        }
        println!("Checked {} TLC cases for {model}", table.lines().count());
    }
}

#[test]
fn mixed_moves_filter_only_the_one_crossing_a_lossy_source() {
    const STRIDE: usize = 256 * 4;
    let mut pixels = vec![0; STRIDE * 128];
    for row in pixels.as_chunks_mut::<STRIDE>().0 {
        for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px.copy_from_slice(&[x as u8, 1, 2, 255]);
        }
    }
    let mut tx = HybridEncoder::new(256, 128, FORMAT, config()).unwrap();
    let mut rx = Compositor::with_history_arena(256, 128, FORMAT, 65_536).unwrap();
    let plan = tx
        .encode_frame(FrameView::new(&pixels, 256, 128, FORMAT).unwrap(), &[])
        .unwrap();
    apply_frame_plan(&mut rx, plan).unwrap();
    let lossy = Rect::new(64, 0, 64, 64);
    tx.mark_rect_for_settle(lossy);
    rx.apply_raw_rect(lossy, &[0; 64 * 64 * 4], 256).unwrap();
    // Only the last column of the upper source intersects the lossy tile.
    let hints = [
        MoveRect::new(1, 0, 128, 0, 64, 64),
        MoveRect::new(1, 64, 128, 64, 64, 64),
    ];
    for row in pixels.as_chunks_mut::<STRIDE>().0 {
        row.copy_within(4..260, 512);
    }
    let plan = tx
        .encode_frame(FrameView::new(&pixels, 256, 128, FORMAT).unwrap(), &hints)
        .unwrap();
    let FramePlan::Update(u) = plan else {
        panic!("missing updates")
    };
    assert_eq!(u.blits().len(), 1);
    assert_eq!(u.blits()[0].src_y, 64);
    apply_frame_plan(&mut rx, plan).unwrap();
    for _ in 0..2 {
        let plan = tx
            .encode_frame(FrameView::new(&pixels, 256, 128, FORMAT).unwrap(), &[])
            .unwrap();
        apply_frame_plan(&mut rx, plan).unwrap();
    }
    assert_eq!(rx.pixel_diff_count(&pixels), 0);
}

#[test]
fn settle_can_reuse_a_committed_tile_but_never_an_aborted_one() {
    use unbezel_stream_hybrid::compositor::CompositorError;
    let mut pixels = scene();
    pixels[0] ^= 1;
    let cfg = HybridConfig {
        max_tile_merge_width: 64,
        max_tile_merge_area: 4096,
        ..config()
    };
    let mut tx = HybridEncoder::new(WIDTH, HEIGHT, FORMAT, cfg).unwrap();
    let mut rx = Compositor::with_history_arena(WIDTH, HEIGHT, FORMAT, 65_536).unwrap();
    let initial = tx.encode_frame(view(&pixels), &[]).unwrap();
    rx.begin_frame();
    apply_frame_plan(&mut rx, initial).unwrap();
    rx.commit_frame();
    tx.mark_rect_for_settle(LEFT);
    rx.apply_raw_rect(LEFT, &[0; 64 * 64 * 4], 256).unwrap();
    assert!(tx.encode_frame(view(&pixels), &[]).unwrap().is_idle());
    let plan = tx.encode_frame(view(&pixels), &[]).unwrap();
    let FramePlan::Update(u) = plan else {
        panic!("missing settle")
    };
    assert_eq!((u.settle_refine_count(), u.history_ref_count()), (1, 1));
    rx.begin_frame();
    apply_frame_plan(&mut rx, plan).unwrap();
    assert!(rx.pixel_diff_count(&pixels) > 0);
    rx.abort_frame();
    let frozen = rx.framebuffer().to_vec();
    assert!(matches!(
        apply_frame_plan(&mut rx, plan),
        Err(CompositorError::HistoryCacheMiss { .. })
    ));
    assert_eq!(rx.framebuffer(), frozen);
    tx.reset();
    let key = tx.encode_frame(view(&pixels), &[]).unwrap();
    apply_frame_plan(&mut rx, key).unwrap();
    assert_eq!(rx.pixel_diff_count(&pixels), 0);
}
