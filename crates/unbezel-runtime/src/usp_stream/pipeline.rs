//! Replay presentation and edge events without moving the user's pointer.
use super::*;
use unbezel_core::{EdgeDecision, EdgeResistanceConfig, EdgeResistanceTracker};
use unbezel_platform::win_elevated::compute_win_unlocked_pointer_delta;
use unbezel_proto::Edge;
use unbezel_stream_hw::{FrameSurface, NativeSurfaceHandle};

#[path = "../../../../formal/usp/replay.rs"]
mod replay;

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC table"]
fn tlc_edge_resistance() {
    replay::check("EdgeResistance", |[path, samples, crossed]| {
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            // The OS can still report the previous point, report the hook
            // coordinate itself, or fail the lookup entirely.
            for lookup in 0..3 {
                let mut tracker = EdgeResistanceTracker::new(EdgeResistanceConfig::default());
                let point = |distance: i32| match edge {
                    Edge::Top => (50, -distance),
                    Edge::Bottom => (50, 99 + distance),
                    Edge::Left => (-distance, 50),
                    Edge::Right => (99 + distance, 50),
                };
                let mut last = point(0);
                let mut did_cross = false;
                let mut now = 1000;
                for op in path.to_string().bytes() {
                    let distance = match op {
                        b'1' => 4,
                        b'2' => 2,
                        // Withdrawal is a movement, including two successive inward samples.
                        b'3' if last == point(-1) => -2,
                        b'3' => -1,
                        b'4' => 0,
                        _ => unreachable!(),
                    };
                    let (x, y) = point(distance);
                    let (system, previous) = match lookup {
                        0 if last != (x, y) => (Some(last), Some(point(-20))),
                        1 => (Some((x, y)), Some(last)),
                        _ => (None, Some(last)),
                    };
                    let ((dx, dy), saved) =
                        compute_win_unlocked_pointer_delta(x, y, system, previous, 100, 100);
                    assert_eq!(saved, point(distance.min(0)), "clamp {path} {edge:?}");
                    assert_eq!((dx, dy), ((x - last.0) as f32, (y - last.1) as f32));
                    last = saved;
                    let push = match edge {
                        Edge::Top => -dy,
                        Edge::Bottom => dy,
                        Edge::Left => -dx,
                        Edge::Right => dx,
                    };
                    assert_eq!(push < 0., distance < 0, "direction {path} {edge:?}");
                    now += 100;
                    if push < 0. {
                        tracker.reset_push();
                    } else {
                        let (decision, _) =
                            tracker.evaluate_slide(edge, push / 4., now, false, false);
                        did_cross = decision == EdgeDecision::Cross;
                    }
                }
                assert_eq!(did_cross, crossed != 0, "dwell {path}");
                let actual = tracker
                    .pending_push()
                    .map_or(0, |(_, start)| 1 + (now - start) / 100);
                assert_eq!(
                    actual,
                    if did_cross { 0 } else { samples },
                    "progress {path}"
                );
            }
        }
    });
}

#[derive(Debug)]
struct Surface {
    color: u8,
    unavailable: Arc<AtomicBool>,
}
impl FrameSurface for Surface {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn width(&self) -> u32 {
        64
    }
    fn height(&self) -> u32 {
        32
    }
    fn pixel_format(&self) -> PixelFormat {
        PixelFormat::Bgra8
    }
    fn native_handle(&self) -> NativeSurfaceHandle {
        NativeSurfaceHandle::CpuBuffer
    }
    fn read_bgra_into(&self, out: &mut [u8]) -> HwResult<()> {
        if self.unavailable.load(Ordering::Relaxed) {
            return Err(HwError::Timeout("readback unavailable".into()));
        }
        out.fill(self.color);
        Ok(())
    }
}

fn visible_buffer(p: &PresentedPixels) -> (*const u8, u32, u32, bool) {
    (
        p.rgba.as_ptr(),
        p.rgba_width,
        p.rgba_height,
        p.gpu_surface.is_some(),
    )
}

fn presentation_surface(
    frame_id: u32,
    from_desktop_compositor: bool,
    unavailable: &Arc<AtomicBool>,
) -> PresentedPixels {
    PresentedPixels {
        revision: 0,
        frame_id,
        width: 64,
        height: 32,
        rgba_width: 0,
        rgba_height: 0,
        rgba: Arc::from([]),
        from_desktop_compositor,
        gpu_surface: Some(Arc::new(Surface {
            color: 50 + frame_id as u8,
            unavailable: Arc::clone(unavailable),
        })),
    }
}

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC table"]
fn tlc_presentation() {
    replay::check("Presentation", |[path, gpu, desktop, size, epoch]| {
        let unavailable = Arc::new(AtomicBool::new(false));
        let surface = |id, desktop| presentation_surface(id, desktop, &unavailable);
        let mut p = surface(0, true);
        let mut cache = Arc::new(Vec::new());
        let mut dims = (0, 0);
        let mut pool = RgbaFramePool::new();
        let mut video = Arc::new(Vec::new());
        let mut scaler = RgbaScaleScratch::new();
        let mut zero_copy = true;
        let mut cas = false;
        for op in path.to_string().bytes() {
            if matches!(op, b'1' | b'2') {
                let (native, target) = resolve_receiver_presentation(
                    Some(UspViewerPresentation::NativeGpuLayer),
                    true,
                    64,
                    32,
                );
                assert!(native && target.is_none());
                p = surface(1 - p.frame_id, op == b'1');
                dims = (0, 0);
                zero_copy = true;
                cas = op == b'2';
                continue;
            }
            let (width, height) = match op {
                b'6' => (32, 16),
                b'5' if p.gpu_surface.is_none() => (p.rgba_width, p.rgba_height),
                _ => (64, 32),
            };
            let pres = if op == b'5' && p.gpu_surface.is_some() {
                UspViewerPresentation::NativeGpuLayer
            } else {
                UspViewerPresentation::CpuScaled { width, height }
            };
            let (_, target) = resolve_receiver_presentation(Some(pres), true, 64, 32);
            // A video frame can coexist with an older desktop compositor.
            // Poison that unrelated source to catch accidental reuse.
            let color = if p.from_desktop_compositor {
                50 + p.frame_id as u8
            } else {
                17
            };
            let fb = vec![color; 64 * 32 * 4];
            let fail = op == b'4';
            let source = (p.frame_id, p.from_desktop_compositor, p.width, p.height);
            let previous = visible_buffer(&p);
            unavailable.store(fail, Ordering::Relaxed);
            let changed = refresh_idle_presented_pixels(
                &mut p,
                Some(pres),
                target,
                (!fail).then_some(&fb),
                &mut cache,
                &mut dims,
                &mut pool,
                &mut video,
                &mut scaler,
                &mut zero_copy,
                &mut cas,
            );
            unavailable.store(false, Ordering::Relaxed);
            // A presentation refresh is not a new visual event. A failed
            // readback must leave the last delivered image available.
            assert_eq!(
                source,
                (p.frame_id, p.from_desktop_compositor, p.width, p.height)
            );
            if !changed {
                assert_eq!(
                    previous,
                    visible_buffer(&p),
                    "redraw replaced the visible image {path}"
                );
            }
            if fail || op == b'5' {
                assert!(!changed, "redraw {path}");
            }
        }
        assert_eq!(u64::from(p.frame_id), epoch);
        assert_eq!(p.from_desktop_compositor, desktop != 0);
        assert_eq!(p.gpu_surface.is_some(), gpu != 0, "visibility {path}");
        assert_eq!(zero_copy, gpu != 0);
        let (w, h) = [(0, 0), (64, 32), (32, 16)][size as usize];
        assert_eq!((p.rgba_width, p.rgba_height), (w, h), "dimensions {path}");
        if gpu == 0 {
            assert!(!cas && !p.rgba.is_empty());
            assert_eq!(p.rgba.len(), (w * h * 4) as usize);
            for px in p.rgba.as_chunks::<4>().0 {
                assert_eq!(px[..3], [50 + epoch as u8; 3], "pixels {path}");
            }
        } else {
            assert!(p.rgba.is_empty());
            assert_eq!(
                p.gpu_surface.unwrap().read_bgra().unwrap()[0],
                50 + epoch as u8
            );
        }
    });
}
