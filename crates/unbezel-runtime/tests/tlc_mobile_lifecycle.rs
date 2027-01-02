//! Exhaustive edge-by-edge replay of `formal/usp/MobileLifecycle.tla` (1,385 TLC transitions)
//! driving the real [`HeadlessMobilePresenter`], [`DeskEngine`], [`MobileGestureMachine`],
//! [`UspStreamRequest`], and [`TransportPathKind`] lifecycle gates.
//!
//! Verifies all four formal invariants across every reachable transition:
//! - `NoGpuSubmitAfterDetach`
//! - `NoBlindInputBeforeFirstFrame`
//! - `NewSessionNeverStoppedByStaleEvent`
//! - `UpgradePreservesParams`

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use unbezel_core::{
    Alignment, DeskEngine, EngineConfig, EngineEffect, EngineInput, PlacedDevice, SpaceLayout,
    mobile_gesture::{GestureInterrupt, MobileGestureMachine},
};
use unbezel_proto::{
    DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Edge, KeyCode, KeyState,
    Platform,
};
use unbezel_runtime::{TransportPathKind, UspStreamMode, UspStreamRequest};
use unbezel_stream_hw::{
    HardwareCursorOverlay, HeadlessMobilePresenter, MobileNativeSurface, MobileSurfacePresenter,
    ViewportTransform,
};

type LifecycleState = [u8; 11];
type LifecycleEdge = [u8; 23];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppState {
    Foreground = 0,
    Resigning = 1,
    Background = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SurfaceState {
    Detached = 0,
    Attached = 1,
    Draining = 2,
}

struct MobileLifecycleHarness {
    app: AppState,
    surface: SurfaceState,
    in_flight: bool,
    transport: TransportPathKind,
    ubrc_bound: bool,
    session_id: u64,
    first_frame_rendered: bool,
    pending_stale_stop_sid: Option<u64>,
    active_request: Option<UspStreamRequest>,
    control_enabled: bool,
    presenter: HeadlessMobilePresenter,
    engine: DeskEngine,
    gestures: MobileGestureMachine,
    rgba_frame: Vec<u8>,
    readback_buf: Vec<u8>,
    now_ms: u64,
}

impl MobileLifecycleHarness {
    fn new() -> Self {
        let local = DeviceInfo::new(
            DeviceId::new("mobile-phone"),
            "iPhone",
            Platform::Ios,
            DeviceRole::Pocket,
            DisplaySpec::from_diagonal_inches(1179, 2556, 6.1, 3.0),
            DeviceCapabilities::desktop_full(),
        );
        let host = DeviceInfo::new(
            DeviceId::new("desktop-host"),
            "Desktop",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(local, 0.0, 0.0))
            .unwrap();
        let mut engine = DeskEngine::new(
            DeviceId::new("mobile-phone"),
            layout,
            EngineConfig::default(),
        )
        .unwrap();
        engine
            .place_or_move_peer_relative(host, Edge::Right, Alignment::Center, 0)
            .unwrap();
        engine.handle(EngineInput::PeerConnected {
            device: DeviceId::new("desktop-host"),
            now_ms: 0,
        });

        Self {
            app: AppState::Foreground,
            surface: SurfaceState::Detached,
            in_flight: false,
            transport: TransportPathKind::Relay,
            ubrc_bound: true,
            session_id: 0,
            first_frame_rendered: false,
            pending_stale_stop_sid: None,
            active_request: None,
            control_enabled: false,
            presenter: HeadlessMobilePresenter::new(),
            engine,
            gestures: MobileGestureMachine::new(),
            rgba_frame: vec![0x80; 16 * 16 * 4],
            readback_buf: vec![0; 16 * 16 * 4],
            now_ms: 1,
        }
    }

    fn transport_code(&self) -> u8 {
        match self.transport {
            TransportPathKind::DirectLan => 0,
            TransportPathKind::Relay => 1,
            TransportPathKind::DirectWanIpv4 | TransportPathKind::DirectWanIpv6 => 2,
        }
    }

    fn snapshot(&self) -> LifecycleState {
        let disp = self
            .active_request
            .map_or(0, |r| u8::try_from(r.display_index).unwrap_or(1));
        let adaptive = self
            .active_request
            .is_some_and(|r| r.mode == UspStreamMode::HybridAdaptive);
        [
            self.app as u8,
            self.surface as u8,
            u8::from(self.in_flight),
            self.transport_code(),
            u8::from(self.ubrc_bound),
            u8::try_from(self.session_id).unwrap(),
            u8::from(self.first_frame_rendered),
            u8::from(self.pending_stale_stop_sid.is_some()),
            disp,
            u8::from(adaptive),
            u8::from(self.control_enabled),
        ]
    }

    fn can_submit_gpu_frame(&self) -> bool {
        self.session_id > 0
            && self.app == AppState::Foreground
            && self.surface == SurfaceState::Attached
            && self.presenter.is_attached()
    }

    /// `FirstFrameGate`: blocks blind remote control before first rendered frame, when
    /// backgrounded/resigning, when view-only, or when no stream session is active.
    fn can_send_control_input(&self) -> bool {
        self.session_id > 0
            && self.app == AppState::Foreground
            && self.control_enabled
            && !self.gestures.view_only()
            && self.first_frame_rendered
    }

    fn try_send_control_input(&mut self) -> bool {
        if !self.can_send_control_input() {
            return false;
        }
        self.now_ms += 1;
        let target = DeviceId::new("desktop-host");
        let _ = self.engine.handle(EngineInput::SetRemoteWindowControl {
            target: Some(target.clone()),
            keyboard_capture: true,
            now_ms: self.now_ms,
        });
        let down = self.engine.handle(EngineInput::LocalKey {
            code: KeyCode::KeyA,
            state: KeyState::Down,
            now_ms: self.now_ms + 1,
        });
        let up = self.engine.handle(EngineInput::LocalKey {
            code: KeyCode::KeyA,
            state: KeyState::Up,
            now_ms: self.now_ms + 2,
        });
        self.now_ms += 2;
        assert!(
            down.iter()
                .any(|e| matches!(e, EngineEffect::SendControl { target: t, .. } if *t == target))
        );
        assert!(
            up.iter()
                .any(|e| matches!(e, EngineEffect::SendControl { target: t, .. } if *t == target))
        );
        true
    }

    fn release_engine_control(&mut self) {
        self.now_ms += 1;
        let _ = self.engine.handle(EngineInput::SetRemoteWindowControl {
            target: None,
            keyboard_capture: false,
            now_ms: self.now_ms,
        });
        assert!(self.engine.remote_window_target().is_none());
        assert!(self.engine.remote_window_held_keys().is_empty());
        assert!(self.engine.remote_window_held_buttons().is_empty());
    }

    fn deliver_stream_stop(&mut self, sid: u64) {
        if sid == self.session_id && self.session_id > 0 {
            self.session_id = 0;
            self.first_frame_rendered = false;
            self.pending_stale_stop_sid = None;
            self.active_request = None;
            self.control_enabled = false;
            self.release_engine_control();
        }
    }

    fn assert_invariants(&mut self, ctx: &str) {
        // NoGpuSubmitAfterDetach
        if self.surface == SurfaceState::Detached {
            assert!(
                !self.in_flight,
                "detached surface has in-flight GPU work: {ctx}"
            );
            assert!(
                !self.presenter.is_attached(),
                "presenter still attached: {ctx}"
            );
            let before = self.presenter.submitted_frames();
            let err = self
                .presenter
                .present_rgba_dirty(&self.rgba_frame, 16, 16, &[]);
            assert!(
                err.is_err(),
                "detached HeadlessMobilePresenter MUST reject GPU submit: {ctx}"
            );
            assert_eq!(self.presenter.submitted_frames(), before);
        }
        if self.app == AppState::Background {
            assert_eq!(
                self.surface,
                SurfaceState::Detached,
                "Background requires detached surface: {ctx}"
            );
            assert!(
                !self.in_flight,
                "Background requires zero in-flight GPU work: {ctx}"
            );
            assert!(!self.presenter.is_attached());
        }

        // NoBlindInputBeforeFirstFrame negative check
        if !self.first_frame_rendered
            || self.session_id == 0
            || self.app != AppState::Foreground
            || !self.control_enabled
        {
            assert!(
                !self.try_send_control_input(),
                "FirstFrameGate failed to block blind/disallowed input: {ctx}"
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    fn apply(&mut self, op: u8) {
        self.now_ms += 1;
        match op {
            // 1 AttachSurface
            1 => {
                assert_eq!(self.app, AppState::Foreground);
                assert_eq!(self.surface, SurfaceState::Detached);
                self.presenter
                    .attach_surface(
                        MobileNativeSurface::IosMetalLayer { layer_ptr: 0x1000 },
                        1179,
                        2556,
                        3.0,
                    )
                    .expect("attach_surface succeeds on foreground");
                assert!(self.presenter.is_attached());
                self.surface = SurfaceState::Attached;
            }
            // 2 BeginResign
            2 => {
                assert_eq!(self.app, AppState::Foreground);
                self.app = AppState::Resigning;
                if self.surface == SurfaceState::Attached {
                    self.surface = SurfaceState::Draining;
                }
                let _ = self.gestures.interrupt(GestureInterrupt::AppBackground);
                self.release_engine_control();
            }
            // 3 CompleteDrain (synchronous detach_sync barrier)
            3 => {
                assert_eq!(self.surface, SurfaceState::Draining);
                self.presenter.detach_sync();
                assert!(!self.presenter.is_attached());
                self.surface = SurfaceState::Detached;
                self.in_flight = false;
            }
            // 4 EnterBackground (only legal after surface == Detached!)
            4 => {
                assert_eq!(self.app, AppState::Resigning);
                assert_eq!(self.surface, SurfaceState::Detached);
                assert!(!self.presenter.is_attached());
                self.app = AppState::Background;
            }
            // 5 ReturnForeground
            5 => {
                assert_eq!(self.app, AppState::Background);
                self.app = AppState::Foreground;
            }
            // 6 StartStream
            6 => {
                assert_eq!(self.app, AppState::Foreground);
                assert_eq!(self.session_id, 0);
                self.transport = TransportPathKind::Relay;
                self.ubrc_bound = true;
                self.session_id = 1;
                self.first_frame_rendered = false;
                self.active_request = Some(UspStreamRequest {
                    mode: UspStreamMode::HybridAdaptive,
                    display_index: 1,
                    ..Default::default()
                });
                self.control_enabled = true;
                let _ = self.gestures.set_view_only(false);
            }
            // 7 SubmitGpuFrame
            7 => {
                assert!(
                    self.can_submit_gpu_frame(),
                    "NoGpuSubmitAfterDetach precondition failed"
                );
                let before = self.presenter.submitted_frames();
                let timing = self
                    .presenter
                    .present_rgba_dirty(&self.rgba_frame, 16, 16, &[])
                    .expect("attached foreground presenter accepts GPU frame");
                assert_eq!((timing.width, timing.height), (16, 16));
                assert_eq!(self.presenter.submitted_frames(), before + 1);
                self.in_flight = true;
                self.first_frame_rendered = true;
            }
            // 8 GpuFrameComplete
            8 => {
                assert!(self.in_flight);
                self.in_flight = false;
                let (w, h) = self
                    .presenter
                    .read_last_frame_bgra_into(&mut self.readback_buf)
                    .expect("completed frame available for readback");
                assert_eq!((w, h), (16, 16));
            }
            // 9 SendControlInput
            9 => {
                assert!(
                    self.try_send_control_input(),
                    "SendControlInput must succeed once FirstFrameGate is open"
                );
            }
            // 10 SwitchTarget (reopens monotonic session 2 preserving request params, re-arms FirstFrameGate)
            10 => {
                assert_eq!(self.session_id, 1);
                assert_eq!(self.app, AppState::Foreground);
                let prev_req = self.active_request.expect("active request");
                let prev_ctrl = self.control_enabled;
                self.pending_stale_stop_sid = Some(self.session_id);
                self.session_id = 2;
                self.first_frame_rendered = false;
                let _ = self.gestures.interrupt(GestureInterrupt::TargetSwitch);
                self.release_engine_control();
                // UpgradePreservesParams: request parameters remain identical.
                assert_eq!(self.active_request, Some(prev_req));
                assert_eq!(self.control_enabled, prev_ctrl);
            }
            // 11 NetworkChanged (Wi-Fi <-> 5G roaming on Relay path)
            11 => {
                assert!(self.session_id > 0);
                assert_eq!(self.transport, TransportPathKind::Relay);
                assert!(self.ubrc_bound);
                self.ubrc_bound = false;
                // Old UDP socket / epoch may emit a late stop event tagged with stale epoch id 0.
                self.pending_stale_stop_sid = Some(self.session_id.saturating_sub(1));
            }
            // 12 UbrcRebind (1-RTT UBRC source rebind preserving session & params)
            12 => {
                assert!(self.session_id > 0);
                assert_eq!(self.transport, TransportPathKind::Relay);
                assert!(!self.ubrc_bound);
                let prev_req = self.active_request;
                let prev_ctrl = self.control_enabled;
                self.ubrc_bound = true;
                assert_eq!(self.active_request, prev_req);
                assert_eq!(self.control_enabled, prev_ctrl);
            }
            // 13 UpgradeToDirectWan (Relay -> DirectWan reopening monotonic session 2 with same params)
            13 => {
                assert_eq!(self.session_id, 1);
                assert_eq!(self.transport, TransportPathKind::Relay);
                assert!(self.ubrc_bound);
                assert_eq!(self.app, AppState::Foreground);
                let prev_req = self.active_request.expect("active request");
                let prev_ctrl = self.control_enabled;
                self.transport = TransportPathKind::DirectWanIpv4;
                self.ubrc_bound = true;
                self.pending_stale_stop_sid = Some(self.session_id);
                self.session_id = 2;
                self.first_frame_rendered = false;
                self.release_engine_control();
                // UpgradePreservesParams: display_index, adapt_display_profile, mode, and ctrl preserved.
                assert_eq!(self.active_request, Some(prev_req));
                assert_eq!(self.control_enabled, prev_ctrl);
            }
            // 14 DeliverStaleStop (superseded session stop MUST NEVER stop active newer session)
            14 => {
                let stale_sid = self
                    .pending_stale_stop_sid
                    .take()
                    .expect("DeliverStaleStop requires pending stale stop");
                let active_before = self.session_id;
                let req_before = self.active_request;
                assert_ne!(
                    stale_sid, active_before,
                    "stale sid must differ from active"
                );
                self.deliver_stream_stop(stale_sid);
                assert_eq!(
                    self.session_id, active_before,
                    "NewSessionNeverStoppedByStaleEvent violated"
                );
                assert_eq!(self.active_request, req_before);
            }
            // 15 ExplicitStop
            15 => {
                let sid = self.session_id;
                assert!(sid > 0);
                self.deliver_stream_stop(sid);
            }
            // 16 ToggleViewOnly
            16 => {
                assert!(self.session_id > 0);
                assert_eq!(self.app, AppState::Foreground);
                self.control_enabled = !self.control_enabled;
                let _ = self.gestures.set_view_only(!self.control_enabled);
                if !self.control_enabled {
                    self.release_engine_control();
                }
            }
            _ => panic!("unknown MobileLifecycle op {op}"),
        }
        self.assert_invariants(&format!("after op {op}"));
    }
}

#[test]
fn detach_sync_blocks_gpu_submit_before_background() {
    let mut h = MobileLifecycleHarness::new();
    h.apply(1); // AttachSurface
    h.apply(6); // StartStream
    h.apply(7); // SubmitGpuFrame
    assert_eq!(h.presenter.submitted_frames(), 1);
    h.apply(2); // BeginResign -> Draining
    h.apply(3); // CompleteDrain -> detach_sync()
    h.apply(4); // EnterBackground
    assert!(!h.presenter.is_attached());
    assert!(
        h.presenter
            .present_rgba_dirty(&h.rgba_frame, 16, 16, &[])
            .is_err()
    );
}

#[test]
fn first_frame_gate_blocks_blind_input_and_upgrade_preserves_params() {
    let mut h = MobileLifecycleHarness::new();
    h.apply(1); // AttachSurface
    h.apply(6); // StartStream (session=1, disp=1, adaptive=true, ctrl=true)
    assert!(
        !h.try_send_control_input(),
        "blind input must be blocked before first frame"
    );
    h.apply(7); // SubmitGpuFrame -> opens FirstFrameGate
    h.apply(9); // SendControlInput succeeds
    h.apply(13); // UpgradeToDirectWan -> session=2, params preserved, FirstFrameGate re-armed
    assert!(
        !h.try_send_control_input(),
        "re-armed FirstFrameGate must block until frame 1"
    );
    h.apply(14); // DeliverStaleStop from session 1 MUST NOT stop session 2
    assert_eq!(h.session_id, 2);
    assert_eq!(h.active_request.unwrap().display_index, 1);
    assert_eq!(
        h.active_request.unwrap().mode,
        UspStreamMode::HybridAdaptive
    );
    h.apply(7); // First frame on session 2
    h.apply(9); // Control input works again
}

#[test]
#[ignore = "run scripts/verify-usp.py to export TLC transitions"]
#[allow(clippy::too_many_lines)]
fn tlc_mobile_lifecycle() {
    let table_path = std::env::var_os("USP_PIPELINE_TABLE")
        .or_else(|| std::env::var_os("USP_MOBILE_LIFECYCLE_TABLE"))
        .expect("USP_PIPELINE_TABLE or USP_MOBILE_LIFECYCLE_TABLE must be set");
    let table = std::fs::read_to_string(table_path).unwrap();
    let mut edges_by_src: HashMap<LifecycleState, Vec<LifecycleEdge>> = HashMap::new();
    let mut total_edges = 0usize;

    for line in table.lines() {
        let row: LifecycleEdge = line
            .split(',')
            .map(|v| v.parse().unwrap())
            .collect::<Vec<u8>>()
            .try_into()
            .unwrap();
        let src: LifecycleState = row[..11].try_into().unwrap();
        edges_by_src.entry(src).or_default().push(row);
        total_edges += 1;
    }
    assert!(total_edges > 0, "empty MobileLifecycle TLC table");

    let init: LifecycleState = [0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0];
    let mut queue: VecDeque<(LifecycleState, Vec<u8>)> = VecDeque::from([(init, Vec::new())]);
    let mut seen: HashSet<LifecycleState> = HashSet::from([init]);
    let mut checked = 0usize;

    while let Some((state, prefix)) = queue.pop_front() {
        let Some(outgoing) = edges_by_src.get(&state) else {
            continue;
        };
        for &edge in outgoing {
            let op = edge[11];
            let expected_dst: LifecycleState = edge[12..23].try_into().unwrap();

            let mut harness = MobileLifecycleHarness::new();
            for &p_op in &prefix {
                harness.apply(p_op);
            }
            assert_eq!(
                harness.snapshot(),
                state,
                "prefix failed to reach source state {state:?}: prefix={prefix:?}"
            );

            harness.apply(op);
            assert_eq!(
                harness.snapshot(),
                expected_dst,
                "MobileLifecycle edge mismatch: src={state:?}, op={op}, prefix={prefix:?}"
            );
            checked += 1;

            if seen.insert(expected_dst) {
                let mut next_prefix = prefix.clone();
                next_prefix.push(op);
                queue.push_back((expected_dst, next_prefix));
            }
        }
    }

    assert_eq!(
        checked, total_edges,
        "BFS missed unreachable/unvisited MobileLifecycle edges"
    );

    // Regression: static 0 B/f desktop cached re-presents (zoom/loupe, resize, 120 Hz cursor)
    // execute only while attached with a cached frame and are immediately fenced by `detach_sync()`.
    let mut static_harness = MobileLifecycleHarness::new();
    static_harness.apply(1); // AttachSurface
    static_harness.apply(6); // StartStream
    static_harness.apply(7); // SubmitGpuFrame
    static_harness
        .presenter
        .set_viewport_transform(ViewportTransform {
            zoom: 2.2,
            magnifier_active: true,
            ..ViewportTransform::default()
        });
    static_harness
        .presenter
        .resize(2556, 1179, 3.0)
        .expect("resize while attached");
    static_harness
        .presenter
        .update_cursor(HardwareCursorOverlay {
            visible: true,
            x: 8.0,
            y: 8.0,
            shape_id: 1,
            hotspot_x: 1,
            hotspot_y: 1,
            width: 4,
            height: 4,
            rgba: Some(Arc::from(vec![0xFFu8; 4 * 4 * 4])),
        });
    let re_presents_before_detach = static_harness.presenter.cached_re_present_count();
    assert_eq!(re_presents_before_detach, 3);
    static_harness.apply(2); // BeginResign
    static_harness.apply(3); // CompleteDrain -> detach_sync()
    static_harness
        .presenter
        .set_viewport_transform(ViewportTransform::default());
    static_harness
        .presenter
        .resize(1179, 2556, 3.0)
        .expect("resize while detached stays fenced");
    static_harness
        .presenter
        .update_cursor(HardwareCursorOverlay {
            visible: true,
            x: 12.0,
            y: 12.0,
            shape_id: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            width: 0,
            height: 0,
            rgba: None,
        });
    assert_eq!(
        static_harness.presenter.cached_re_present_count(),
        re_presents_before_detach,
        "cached re-presents must never submit GPU work after detach_sync()"
    );
    println!("Checked {checked} TLC cases for MobileLifecycle");
}
