//! Replay presentation and edge events without moving the user's pointer.
use super::*;
use unbezel_core::{
    CrossingMode, DeskEngine, EdgeDecision, EdgeResistanceConfig, EdgeResistanceTracker,
    EngineConfig, EngineEffect, EngineInput, LockRank, OrderedMutex, PlacedDevice, SpaceLayout,
};
use unbezel_platform::win_elevated::compute_win_unlocked_pointer_delta;
use unbezel_proto::{
    DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge, Platform,
};
use unbezel_stream_hw::{
    FrameSurface, HeadlessMobilePresenter, MobileSurfacePresenter, NativeSurfaceHandle,
    PlatformVsyncTracker,
};

#[path = "../../../../formal/usp/replay.rs"]
mod replay;

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC table"]
#[allow(clippy::too_many_lines)]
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

    // Regression: removing PortalSlot and resolving shared-edge neighbors purely via 2D global
    // coordinates must preserve EdgeResistance.Direction (outward push accumulates on the target's
    // 2D sub-segment, inward withdrawal resets immediately, and deliberate dwell enters the peer).
    let local = DeviceInfo::new(
        DeviceId::new("local"),
        "Local",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec {
            pixel_width: 2000,
            pixel_height: 1000,
            physical_width_mm: 600.0,
            physical_height_mm: 300.0,
            scale_factor: 1.0,
        },
        DeviceCapabilities::desktop_full(),
    );
    let peer_dev = |id: &str| {
        DeviceInfo::new(
            DeviceId::new(id),
            id,
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec {
                pixel_width: 1000,
                pixel_height: 500,
                physical_width_mm: 300.0,
                physical_height_mm: 150.0,
                scale_factor: 1.0,
            },
            DeviceCapabilities::desktop_full(),
        )
    };
    let mut layout = SpaceLayout::new();
    layout
        .upsert_device(PlacedDevice::new(local.clone(), 0.0, 0.0))
        .expect("local");
    layout
        .upsert_device(PlacedDevice::new(peer_dev("top"), 600.0, 0.0))
        .expect("top peer");
    layout
        .upsert_device(PlacedDevice::new(peer_dev("bot"), 600.0, 150.0))
        .expect("bot peer");
    let mut engine = DeskEngine::new(local.id, layout, EngineConfig::default()).expect("engine");
    let _ = engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("top"),
        now_ms: 100,
    });
    let _ = engine.handle(EngineInput::PeerConnected {
        device: DeviceId::new("bot"),
        now_ms: 100,
    });
    let _ = engine.handle(EngineInput::SetPeerCrossingMode {
        device: DeviceId::new("top"),
        mode: CrossingMode::SlideScreen,
    });
    let _ = engine.handle(EngineInput::SetPeerCrossingMode {
        device: DeviceId::new("bot"),
        mode: CrossingMode::SlideScreen,
    });

    // Push into upper half of Right edge -> EdgeApproach reports [0.0, 0.5] sub-segment for `top`.
    let out1 = engine.handle(EngineInput::LocalPointerMove {
        x_px: 1999.0,
        y_px: 250.0,
        dx_px: 4.0,
        dy_px: 0.0,
        now_ms: 1_000,
    });
    assert!(out1.iter().any(|o| matches!(
        o,
        EngineEffect::EdgeApproach {
            target,
            edge: Edge::Right,
            start_ratio,
            end_ratio,
            progress,
            ..
        } if target == &DeviceId::new("top")
            && *start_ratio < 0.01
            && (*end_ratio - 0.5).abs() < 0.01
            && *progress > 0.0
    )));

    // Withdraw inward -> resets dwell progress immediately (EdgeResistance.Direction).
    let out_withdraw = engine.handle(EngineInput::LocalPointerMove {
        x_px: 1995.0,
        y_px: 250.0,
        dx_px: -4.0,
        dy_px: 0.0,
        now_ms: 1_100,
    });
    assert!(!out_withdraw.iter().any(|o| matches!(
        o,
        EngineEffect::SlideFocusEntered { .. } | EngineEffect::FocusChanged(_)
    )));

    // Fresh deliberate push across 3 samples (>= 200 ms) enters `top` cleanly.
    let _ = engine.handle(EngineInput::LocalPointerMove {
        x_px: 1999.0,
        y_px: 250.0,
        dx_px: 4.0,
        dy_px: 0.0,
        now_ms: 1_200,
    });
    let _ = engine.handle(EngineInput::LocalPointerMove {
        x_px: 1999.0,
        y_px: 250.0,
        dx_px: 2.0,
        dy_px: 0.0,
        now_ms: 1_300,
    });
    let out_cross = engine.handle(EngineInput::LocalPointerMove {
        x_px: 1999.0,
        y_px: 250.0,
        dx_px: 4.0,
        dy_px: 0.0,
        now_ms: 1_450,
    });
    assert!(out_cross.iter().any(|o| matches!(
        o,
        EngineEffect::SlideFocusEntered { target, edge: Edge::Right, .. }
            if target == &DeviceId::new("top")
    )));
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
#[allow(clippy::too_many_lines)]
fn tlc_presentation() {
    replay::check("Presentation", |[path, gpu, desktop, size, epoch]| {
        let unavailable = Arc::new(AtomicBool::new(false));
        let surface = |id, desktop| presentation_surface(id, desktop, &unavailable);
        let handle = ViewerPresentationHandle::standalone(None, true);
        let reader = handle.reader();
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
                handle.set(UspViewerPresentation::NativeGpuLayer);
                let (pres, native, target) = reader.resolve(64, 32);
                assert_eq!(pres, Some(UspViewerPresentation::NativeGpuLayer));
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
            handle.set(pres);
            let (resolved_pres, _, target) = reader.resolve(64, 32);
            assert_eq!(resolved_pres, Some(pres));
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
                resolved_pres,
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
        // Partial video replaces its own region only, scaled or not.
        let lossless = vec![200; 64 * 32 * 4];
        for target in [None, Some((32, 16))] {
            let (shown, w, _) = read_surface_rgba_for_viewer(
                &*presentation_surface(epoch as u32, true, &unavailable)
                    .gpu_surface
                    .unwrap(),
                64,
                32,
                target,
                Some(&lossless),
                Some((&[1, 0], 2, 1, 32)),
                &mut pool,
                &mut video,
                &mut scaler,
            );
            let shown = shown.unwrap();
            assert_eq!(shown[0], 50 + epoch as u8);
            assert_eq!(shown[(w as usize - 1) * 4], 200, "outside the region");
        }
        drop(handle);
        assert_eq!(reader.current(), None);
    });

    // Regression for mobile zero-copy `MobileSurfacePresenter` sink registration under
    // `Presentation.Visible`: only attached sinks resolve from `active_mobile_gpu_presenter`,
    // detaching immediately gates GPU submission, and unregistering leaves no stale entry.
    let owner_id = allocate_usp_viewer_presentation_owner();
    let attached = Arc::new(AtomicBool::new(false));
    let presenter: Arc<OrderedMutex<Box<dyn MobileSurfacePresenter>>> =
        Arc::new(OrderedMutex::new(
            Box::new(HeadlessMobilePresenter::new()),
            LockRank::LEAF,
            "tlc_presentation_mobile_gpu",
        ));
    let vsync = Arc::new(PlatformVsyncTracker::new());
    ViewerPresentationHandle::register_mobile_gpu_presenter(
        owner_id,
        Arc::clone(&attached),
        Arc::clone(&presenter),
        Arc::clone(&vsync),
    );
    assert!(
        ViewerPresentationReader::active_mobile_gpu_presenter()
            .is_none_or(|(_, slot)| !Arc::ptr_eq(&slot, &presenter)),
        "detached mobile presenter must never resolve as active"
    );

    attached.store(true, Ordering::Release);
    let (active_flag, active_slot) = ViewerPresentationReader::active_mobile_gpu_presenter()
        .expect("attached mobile presenter must resolve as active");
    assert!(Arc::ptr_eq(&active_flag, &attached));
    assert!(Arc::ptr_eq(&active_slot, &presenter));
    assert!(ViewerPresentationReader::active_mobile_vsync().is_some());

    attached.store(false, Ordering::Release);
    assert!(
        ViewerPresentationReader::active_mobile_gpu_presenter()
            .is_none_or(|(_, slot)| !Arc::ptr_eq(&slot, &presenter)),
        "flipping attached gate to false must immediately block mobile presenter resolution"
    );

    ViewerPresentationHandle::unregister_mobile_gpu_presenter(owner_id);
    attached.store(true, Ordering::Release);
    assert!(
        ViewerPresentationReader::active_mobile_gpu_presenter()
            .is_none_or(|(_, slot)| !Arc::ptr_eq(&slot, &presenter)),
        "unregistered mobile presenter must remain absent even if attached flips back"
    );
}

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC table"]
fn tlc_congestion_loop() {
    replay::check("CongestionLoop", |[path, rate, pacing, cap, _]| {
        // Runtime transport_dialer + sender_pipeline invariants for CongestionLoop.LocalOnly:
        // peer-QUIC fallback uses the 1.25x pacer ratio and caps Quinn's internal send buffer
        // at PEER_QUIC_MAX_BUFFERED_BYTES (64 KiB) with urgent headroom reserved so local
        // backpressure constrains media admission without poisoning network rate estimation.
        assert_eq!(PEER_QUIC_MAX_BUFFERED_BYTES, 64 * 1024);
        const { assert!(PEER_QUIC_URGENT_HEADROOM_BYTES >= 32 * 1024) };
        let pacer = MicrosecondPacer::new(rate * 1250, WAN_RELAY_PACER_BURST_US);
        assert_eq!(pacer.target_bps(), pacing * 1000, "pacer ratio {path}");
        let expected_cap =
            (pacer.target_bps() / 800).clamp(4 * 1024, PEER_QUIC_MAX_BUFFERED_BYTES as u64);
        assert_eq!(expected_cap, cap, "runtime Quinn backlog cap {path}");
        assert!(cap * 8 <= 14 * pacing, "bounded queue {path}");

        let mut cfg = SenderConfig::new(1920, 1080, 60, StreamMode::HybridAdaptive);
        configure_wan_relay_sender(&mut cfg, 80_000, Some(rate as u32));
        assert!(cfg.enable_pacer, "pacer enabled {path}");
        assert_eq!(cfg.cc.profile, LinkProfile::WanRelay);
        assert_eq!(
            cfg.cc.initial_bitrate_bps,
            (rate * 1000).clamp(WAN_RELAY_MIN_BITRATE_BPS, WAN_RELAY_MAX_BITRATE_BPS),
            "wan initial bitrate {path}"
        );
        const { assert!(PEER_QUIC_MEDIA_QUEUE_CAPACITY > 0) };
        assert!(
            cfg.hybrid.classifier.max_settle_bytes_per_frame
                <= WAN_RELAY_MAX_SETTLE_BYTES_PER_FRAME
        );
    });
}
