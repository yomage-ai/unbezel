//! Random event orders against [`DeskEngine`], checked from the outside: a model applies every
//! emitted effect the way the real peers and the local OS shell would, and must agree with the
//! engine after each step.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use unbezel_core::{
    Alignment, CrossingMode, DeskEngine, EngineConfig, EngineEffect, EngineInput, PlacedDevice,
    SpaceLayout, WorkspaceMode,
};
use unbezel_proto::{
    ButtonState, ControlMessage, DatagramFrame, DeviceCapabilities, DeviceId, DeviceInfo,
    DeviceRole, DisplaySpec, Edge, KeyCode, KeyState, MouseButton, Platform, WakeDisplayResult,
};

const LOCAL: &str = "win";
const PEERS: [&str; 2] = ["mac", "side"];

/// Modifiers whose translation differs per platform and app, plus the keys of both escape gestures.
const KEYS: [KeyCode; 8] = [
    KeyCode::ControlLeft,
    KeyCode::MetaLeft,
    KeyCode::AltLeft,
    KeyCode::ShiftLeft,
    KeyCode::KeyA,
    KeyCode::KeyC,
    KeyCode::Escape,
    KeyCode::Backspace,
];
const BUTTONS: [MouseButton; 2] = [MouseButton::Left, MouseButton::Right];

#[derive(Debug, Clone)]
enum Step {
    Wait(u64),
    Connect(usize),
    Heartbeat(usize),
    Disconnect(usize),
    Remove(usize),
    Focus(usize),
    FocusLocal,
    Escape,
    /// Moves the pointer against an edge hard enough to cross once the dwell time has passed.
    Push(Edge),
    Move(f32, f32),
    Key(usize, bool),
    Button(usize, bool),
    Foreground(usize, bool),
    IdleTimeout(usize, bool),
    CrossingMode(usize, bool),
}

fn step() -> impl Strategy<Value = Step> {
    let peer = 0..PEERS.len();
    let edge = prop_oneof![
        Just(Edge::Left),
        Just(Edge::Right),
        Just(Edge::Top),
        Just(Edge::Bottom)
    ];
    prop_oneof![
        3 => (1..400u64).prop_map(Step::Wait),
        2 => peer.clone().prop_map(Step::Connect),
        3 => peer.clone().prop_map(Step::Heartbeat),
        1 => peer.clone().prop_map(Step::Disconnect),
        1 => peer.clone().prop_map(Step::Remove),
        3 => peer.clone().prop_map(Step::Focus),
        1 => Just(Step::FocusLocal),
        1 => Just(Step::Escape),
        3 => edge.prop_map(Step::Push),
        2 => (-300.0..300.0f32, -300.0..300.0f32).prop_map(|(x, y)| Step::Move(x, y)),
        8 => (0..KEYS.len(), any::<bool>()).prop_map(|(k, down)| Step::Key(k, down)),
        3 => (0..BUTTONS.len(), any::<bool>()).prop_map(|(b, down)| Step::Button(b, down)),
        1 => (peer.clone(), any::<bool>()).prop_map(|(p, term)| Step::Foreground(p, term)),
        1 => (peer.clone(), any::<bool>()).prop_map(|(p, slow)| Step::IdleTimeout(p, slow)),
        2 => (peer, any::<bool>()).prop_map(|(p, slide)| Step::CrossingMode(p, slide)),
    ]
}

fn device(id: &str, platform: Platform) -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new(id),
        id,
        platform,
        DeviceRole::Control,
        DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
        DeviceCapabilities::desktop_full(),
    )
}

fn placement(peer: usize) -> (DeviceInfo, Edge) {
    match peer {
        0 => (device(PEERS[0], Platform::MacOs), Edge::Right),
        _ => (device(PEERS[1], Platform::Windows), Edge::Left),
    }
}

/// What a peer's OS believes is pressed, and whether it was told it has focus.
#[derive(Debug, Default)]
struct Receiver {
    keys: BTreeSet<KeyCode>,
    buttons: BTreeSet<MouseButton>,
    focused: bool,
}

#[derive(Debug, Default)]
struct World {
    receivers: BTreeMap<String, Receiver>,
    captured: bool,
    generation: u64,
    active_slide: Option<(String, Edge)>,
    approach_active: Option<(String, Edge)>,
}

impl World {
    fn apply(&mut self, effects: &[EngineEffect]) {
        for effect in effects {
            match effect {
                EngineEffect::SendControl { target, message } => {
                    self.receive(target.as_str(), message);
                }
                EngineEffect::SendDatagram { target, frame } => {
                    if matches!(frame, DatagramFrame::PointerDelta { .. }) {
                        let focused = self.receivers.entry(target.to_string()).or_default().focused;
                        assert!(focused, "pointer motion sent to {target}, which has no focus");
                    }
                }
                EngineEffect::CaptureLocalInput { .. } => {
                    assert!(!self.captured, "local input captured twice");
                    self.captured = true;
                }
                EngineEffect::ReleaseLocalInput { .. } => {
                    assert!(self.captured, "local input released without a capture");
                    self.captured = false;
                }
                EngineEffect::FocusChanged(focus) => {
                    assert!(focus.generation > self.generation, "focus generation went back");
                    self.generation = focus.generation;
                }
                EngineEffect::EdgeApproach {
                    target,
                    edge,
                    progress,
                    start_ratio,
                    end_ratio,
                    monitor_index: _,
                } => {
                    assert!(
                        (0.0..=1.0).contains(progress),
                        "EdgeApproach progress out of bounds: {progress}"
                    );
                    assert!(
                        *start_ratio >= 0.0 && *end_ratio <= 1.0 && *end_ratio > *start_ratio,
                        "EdgeApproach segment out of bounds: [{start_ratio}, {end_ratio}]"
                    );
                    if *progress == 0.0 {
                        assert_eq!(
                            self.approach_active,
                            Some((target.to_string(), *edge)),
                            "cleared EdgeApproach that was not active"
                        );
                        self.approach_active = None;
                    } else {
                        self.approach_active = Some((target.to_string(), *edge));
                    }
                }
                EngineEffect::SlideFocusEntered { target, edge, .. } => {
                    assert!(
                        self.active_slide.is_none(),
                        "SlideFocusEntered({target}, {edge:?}) while {:?} still active",
                        self.active_slide
                    );
                    self.active_slide = Some((target.to_string(), *edge));
                }
                EngineEffect::SlideFocusExited { target, edge, .. } => {
                    assert_eq!(
                        self.active_slide,
                        Some((target.to_string(), *edge)),
                        "SlideFocusExited mismatched active slide"
                    );
                    self.active_slide = None;
                }
                _ => {}
            }
        }
    }

    fn receive(&mut self, target: &str, message: &ControlMessage) {
        let peer = self.receivers.entry(target.to_owned()).or_default();
        match message {
            ControlMessage::Key { code, state } => {
                assert!(peer.focused, "key sent to {target}, which has no focus");
                match state {
                    KeyState::Down => peer.keys.insert(*code),
                    KeyState::Up => peer.keys.remove(code),
                };
            }
            ControlMessage::MouseButton { button, state } => {
                assert!(peer.focused, "button sent to {target}, which has no focus");
                match state {
                    ButtonState::Down => peer.buttons.insert(*button),
                    ButtonState::Up => peer.buttons.remove(button),
                };
            }
            ControlMessage::FocusEnter { .. } => peer.focused = true,
            ControlMessage::FocusLeave { .. } => peer.focused = false,
            // `ReleaseAllInputs` is only the fallback for a release that got lost, so it does not
            // excuse the engine from releasing each key and button it pressed.
            _ => {}
        }
    }

    fn check(&self, engine: &DeskEngine) {
        let active = engine.focus().active_device.as_str();
        let remote = active != LOCAL;
        assert_eq!(self.captured, remote, "local input must be captured exactly while remote");
        assert!(engine.layout().get(&engine.focus().active_device).is_some());
        if remote {
            let peer = engine.peer_state(&engine.focus().active_device);
            assert!(peer.is_some_and(|p| p.connected), "focus is on {active}, which is offline");
        }
        for (id, peer) in &self.receivers {
            assert_eq!(peer.focused, id == active, "{id} disagrees about having focus");
            if id != active {
                assert!(peer.keys.is_empty(), "{id} is left holding {:?}", peer.keys);
                assert!(peer.buttons.is_empty(), "{id} is left holding {:?}", peer.buttons);
            }
        }
        if let Some(peer) = self.receivers.get(active) {
            assert!(peer.keys.iter().eq(engine.remote_held_keys()));
            assert!(peer.buttons.iter().eq(engine.remote_held_buttons()));
        }
        let display = engine
            .layout()
            .get(&engine.focus().active_device)
            .unwrap()
            .info
            .display;
        let (x, y) = engine.cursor_px();
        assert!((0.0..display.pixel_width as f32).contains(&x), "cursor x {x} is off screen");
        assert!((0.0..display.pixel_height as f32).contains(&y), "cursor y {y} is off screen");
        let engine_slide = engine.active_slide().map(|(id, e)| (id.to_string(), e));
        assert_eq!(self.active_slide, engine_slide, "active slide mismatch");
        if let Some((ref slide_id, _)) = self.active_slide {
            assert_eq!(
                active, LOCAL,
                "SlideScreen must keep edge focus local (no cursor lock) for {slide_id}"
            );
            assert!(
                !self.captured,
                "SlideScreen must never lock local OS cursor via CaptureLocalInput"
            );
            let peer = engine.peer_state(&DeviceId::new(slide_id.as_str()));
            assert!(
                peer.is_some_and(|p| p.connected),
                "slide active for offline peer {slide_id}"
            );
        }
    }
}

struct Sim {
    engine: DeskEngine,
    world: World,
    now_ms: u64,
}

impl Sim {
    fn new() -> Self {
        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(device(LOCAL, Platform::Windows), 0.0, 0.0))
            .unwrap();
        let engine =
            DeskEngine::new(DeviceId::new(LOCAL), layout, EngineConfig::default()).unwrap();
        let mut sim = Self {
            engine,
            world: World::default(),
            now_ms: 0,
        };
        for peer in 0..PEERS.len() {
            sim.run(&Step::Connect(peer));
        }
        sim
    }

    fn run(&mut self, step: &Step) {
        let now_ms = self.now_ms;
        let id = |peer: &usize| DeviceId::new(PEERS[*peer]);
        let input = match step {
            Step::Wait(ms) => {
                self.now_ms += ms;
                EngineInput::Tick { now_ms: self.now_ms }
            }
            Step::Connect(peer) => {
                // A removed peer has no screen until it is placed again.
                if self.engine.layout().get(&id(peer)).is_none() {
                    let (info, edge) = placement(*peer);
                    self.engine
                        .place_or_move_peer_relative(info, edge, Alignment::Center, now_ms)
                        .unwrap();
                }
                EngineInput::PeerConnected { device: id(peer), now_ms }
            }
            Step::Heartbeat(peer) => EngineInput::HeartbeatReceived { device: id(peer), now_ms },
            Step::Disconnect(peer) => EngineInput::PeerDisconnected { device: id(peer), now_ms },
            Step::Remove(peer) => {
                let effects = self.engine.remove_peer_device(&id(peer), now_ms);
                self.settle(&effects);
                return;
            }
            Step::Focus(peer) => EngineInput::FocusDevice { target: id(peer), now_ms },
            Step::FocusLocal => EngineInput::FocusDevice {
                target: DeviceId::new(LOCAL),
                now_ms,
            },
            Step::Escape => EngineInput::EmergencyEscape { now_ms },
            Step::Push(edge) => {
                let (dx, dy) = match edge {
                    Edge::Left => (-2500.0, 0.0),
                    Edge::Right => (2500.0, 0.0),
                    Edge::Top => (0.0, -2500.0),
                    Edge::Bottom => (0.0, 2500.0),
                };
                self.pointer(dx, dy)
            }
            Step::Move(dx, dy) => self.pointer(*dx, *dy),
            Step::Key(key, down) => EngineInput::LocalKey {
                code: KEYS[*key],
                state: if *down { KeyState::Down } else { KeyState::Up },
                now_ms,
            },
            Step::Button(button, down) => EngineInput::LocalMouseButton {
                button: BUTTONS[*button],
                state: if *down { ButtonState::Down } else { ButtonState::Up },
            },
            Step::Foreground(peer, terminal) => EngineInput::SetForegroundApp {
                device: id(peer),
                app_name: Some(if *terminal { "Terminal" } else { "Finder" }.to_owned()),
            },
            Step::IdleTimeout(peer, slow) => {
                self.engine
                    .set_idle_timeout(&id(peer), slow.then_some(35_000));
                return;
            }
            Step::CrossingMode(peer, slide) => EngineInput::SetPeerCrossingMode {
                device: id(peer),
                mode: if *slide {
                    CrossingMode::SlideScreen
                } else {
                    CrossingMode::Physical
                },
            },
        };
        let effects = self.engine.handle(input);
        self.settle(&effects);
    }

    fn pointer(&self, dx_px: f32, dy_px: f32) -> EngineInput {
        let (x, y) = self.engine.cursor_px();
        EngineInput::LocalPointerMove {
            x_px: x + dx_px,
            y_px: y + dy_px,
            dx_px,
            dy_px,
            now_ms: self.now_ms,
        }
    }

    fn settle(&mut self, effects: &[EngineEffect]) {
        self.world.apply(effects);
        self.world.check(&self.engine);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2_000, ..ProptestConfig::default() })]

    #[test]
    fn no_event_order_strands_input_or_focus(steps in prop::collection::vec(step(), 1..80)) {
        let mut sim = Sim::new();
        for step in &steps {
            sim.run(step);
        }
        // Silence from every peer must always hand the keyboard and mouse back.
        sim.run(&Step::Wait(EngineConfig::default().heartbeat_timeout_ms + 1));
        prop_assert_eq!(sim.engine.focus().active_device.as_str(), LOCAL);
        prop_assert!(sim.world.active_slide.is_none());
    }
}

#[test]
fn stale_edge_dwell_never_crosses_after_heartbeat_silence() {
    let mut sim = Sim::new();
    for step in [
        Step::Remove(1),
        Step::Push(Edge::Left),
        Step::Connect(1),
        Step::Move(-49.63488, 0.0),
        Step::IdleTimeout(1, true),
        Step::Wait(EngineConfig::default().heartbeat_timeout_ms + 1),
    ] {
        sim.run(&step);
    }
    assert_eq!(sim.engine.focus().active_device.as_str(), LOCAL);
    assert!(sim.world.active_slide.is_none());
}

/// Guards the generator: if it stopped reaching these states the property would pass vacuously.
#[test]
fn random_steps_reach_the_interesting_states() {
    use proptest::{strategy::ValueTree, test_runner::TestRunner};

    let mut runner = TestRunner::deterministic();
    let (mut crossed, mut lost_while_holding, mut peer_to_peer) = (0, 0, 0);
    for _ in 0..500 {
        let steps = prop::collection::vec(step(), 1..80)
            .new_tree(&mut runner)
            .unwrap()
            .current();
        let mut sim = Sim::new();
        for step in &steps {
            let before = sim.engine.focus().active_device.clone();
            let holding = !sim.engine.remote_held_keys().is_empty();
            sim.run(step);
            let after = &sim.engine.focus().active_device;
            let changed = before != *after;
            crossed += u32::from(changed && matches!(step, Step::Push(_)));
            peer_to_peer +=
                u32::from(changed && before.as_str() != LOCAL && after.as_str() != LOCAL);
            lost_while_holding += u32::from(
                changed
                    && holding
                    && matches!(step, Step::Wait(_) | Step::Disconnect(_) | Step::Remove(_)),
            );
        }
    }
    assert!(crossed > 50, "edge crossings: {crossed}");
    assert!(peer_to_peer > 50, "peer to peer switches: {peer_to_peer}");
    assert!(lost_while_holding > 50, "peers lost with keys held: {lost_while_holding}");
}

#[derive(Debug, Clone)]
enum RemoteWindowStep {
    Wait(u64),
    Connect(usize),
    Heartbeat(usize),
    Disconnect(usize),
    Remove(usize),
    FocusEdge(usize),
    FocusLocal,
    Escape,
    SetControl(Option<usize>, bool),
    SetRelativeLock(Option<usize>, bool),
    PointerMove(usize, f32, f32),
    LocalPointerDelta(f32, f32),
    LocalMouseButton(usize, bool),
    MouseButton(usize, usize, bool),
    Scroll(usize, f32, f32),
    Hotkey(usize, usize),
    LocalKey(usize, bool),
}

fn remote_window_step() -> impl Strategy<Value = RemoteWindowStep> {
    let peer = 0..PEERS.len();
    prop_oneof![
        2 => (1..400u64).prop_map(RemoteWindowStep::Wait),
        2 => peer.clone().prop_map(RemoteWindowStep::Connect),
        2 => peer.clone().prop_map(RemoteWindowStep::Heartbeat),
        1 => peer.clone().prop_map(RemoteWindowStep::Disconnect),
        1 => peer.clone().prop_map(RemoteWindowStep::Remove),
        2 => peer.clone().prop_map(RemoteWindowStep::FocusEdge),
        1 => Just(RemoteWindowStep::FocusLocal),
        1 => Just(RemoteWindowStep::Escape),
        4 => (prop::option::of(peer.clone()), any::<bool>())
            .prop_map(|(p, kb)| RemoteWindowStep::SetControl(p, kb)),
        3 => (prop::option::of(peer.clone()), any::<bool>())
            .prop_map(|(p, locked)| RemoteWindowStep::SetRelativeLock(p, locked)),
        3 => (peer.clone(), -200.0..2200.0f32, -200.0..1300.0f32)
            .prop_map(|(p, x, y)| RemoteWindowStep::PointerMove(p, x, y)),
        3 => (-40.0..40.0f32, -40.0..40.0f32)
            .prop_map(|(dx, dy)| RemoteWindowStep::LocalPointerDelta(dx, dy)),
        3 => (0..BUTTONS.len(), any::<bool>())
            .prop_map(|(b, d)| RemoteWindowStep::LocalMouseButton(b, d)),
        4 => (peer.clone(), 0..BUTTONS.len(), any::<bool>())
            .prop_map(|(p, b, d)| RemoteWindowStep::MouseButton(p, b, d)),
        2 => (peer.clone(), -6.0..6.0f32, -6.0..6.0f32)
            .prop_map(|(p, dx, dy)| RemoteWindowStep::Scroll(p, dx, dy)),
        2 => (peer, 0..3usize).prop_map(|(p, h)| RemoteWindowStep::Hotkey(p, h)),
        6 => (0..KEYS.len(), any::<bool>()).prop_map(|(k, d)| RemoteWindowStep::LocalKey(k, d)),
    ]
}

#[derive(Debug, Default)]
struct RemoteWindowWorld {
    receivers: BTreeMap<String, Receiver>,
    captured: bool,
    kb_passthrough: bool,
    max_generation: u64,
}

impl RemoteWindowWorld {
    fn apply(&mut self, effects: &[EngineEffect]) {
        for effect in effects {
            match effect {
                EngineEffect::SendControl { target, message } => {
                    let peer = self.receivers.entry(target.to_string()).or_default();
                    match message {
                        ControlMessage::FocusEnter { generation, .. } => {
                            assert!(
                                *generation > self.max_generation,
                                "FocusEnter generation went backwards: {generation} <= {}",
                                self.max_generation
                            );
                            self.max_generation = *generation;
                            peer.focused = true;
                        }
                        ControlMessage::FocusLeave { generation, .. } => {
                            assert!(
                                *generation >= self.max_generation,
                                "FocusLeave generation went backwards: {generation} < {}",
                                self.max_generation
                            );
                            self.max_generation = *generation;
                            peer.focused = false;
                        }
                        ControlMessage::Key { code, state } => {
                            assert!(peer.focused, "Key sent to unfocused peer {target}");
                            match state {
                                KeyState::Down => peer.keys.insert(*code),
                                KeyState::Up => peer.keys.remove(code),
                            };
                        }
                        ControlMessage::MouseButton { button, state } => {
                            assert!(peer.focused, "MouseButton sent to unfocused peer {target}");
                            match state {
                                ButtonState::Down => peer.buttons.insert(*button),
                                ButtonState::Up => peer.buttons.remove(button),
                            };
                        }
                        _ => {}
                    }
                }
                EngineEffect::SendDatagram {
                    frame: DatagramFrame::PointerWarp { seq, .. },
                    ..
                } => {
                    assert!(
                        u64::from(*seq) >= self.max_generation,
                        "PointerWarp seq regressed below generation: {seq} < {}",
                        self.max_generation
                    );
                    self.max_generation = self.max_generation.max(u64::from(*seq));
                }
                EngineEffect::CaptureLocalInput { .. } => {
                    assert!(!self.captured, "captured twice");
                    self.captured = true;
                }
                EngineEffect::ReleaseLocalInput { .. } => {
                    assert!(self.captured, "released without capture");
                    self.captured = false;
                }
                EngineEffect::SetKeyboardPassthrough { enabled } => {
                    assert_ne!(
                        self.kb_passthrough, *enabled,
                        "duplicate SetKeyboardPassthrough({enabled})"
                    );
                    self.kb_passthrough = *enabled;
                }
                _ => {}
            }
        }
    }

    fn check(&self, engine: &DeskEngine) {
        let edge_active = engine.focus().active_device.as_str();
        let rw_active = engine.remote_window_target().map(DeviceId::as_str);
        assert!(
            !(edge_active != LOCAL && rw_active.is_some()),
            "edge roaming ({edge_active}) and remote window ({rw_active:?}) must be mutually exclusive"
        );
        assert_eq!(
            self.captured,
            edge_active != LOCAL || engine.remote_window_relative_lock()
        );
        assert_eq!(self.kb_passthrough, engine.remote_window_keyboard_capture());
        if engine.remote_window_relative_lock() {
            assert!(rw_active.is_some(), "relative lock active without target");
            assert!(
                self.kb_passthrough,
                "relative lock must keep keyboard passthrough active"
            );
        }
        if self.kb_passthrough {
            assert!(rw_active.is_some(), "kb_passthrough active without target");
        }
        let active_remote = if edge_active == LOCAL {
            rw_active
        } else {
            Some(edge_active)
        };
        for (id, peer) in &self.receivers {
            let is_active = active_remote == Some(id.as_str());
            assert_eq!(peer.focused, is_active, "{id} focus mismatch");
            if !is_active {
                assert!(peer.keys.is_empty(), "{id} stranded keys {:?}", peer.keys);
                assert!(
                    peer.buttons.is_empty(),
                    "{id} stranded buttons {:?}",
                    peer.buttons
                );
            }
        }
        if let Some(target) = rw_active
            && let Some(peer) = self.receivers.get(target)
        {
            assert!(peer.keys.iter().eq(engine.remote_window_held_keys()));
            assert!(peer.buttons.iter().eq(engine.remote_window_held_buttons()));
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1_000, ..ProptestConfig::default() })]

    #[test]
    fn remote_window_control_never_strands_keys_buttons_or_focus_generation(
        steps in prop::collection::vec(remote_window_step(), 1..80)
    ) {
        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(device(LOCAL, Platform::Windows), 0.0, 0.0))
            .unwrap();
        let mut engine =
            DeskEngine::new(DeviceId::new(LOCAL), layout, EngineConfig::default()).unwrap();
        let mut world = RemoteWindowWorld::default();
        let mut now_ms = 0u64;
        for (peer, &peer_name) in PEERS.iter().enumerate() {
            let (info, edge) = placement(peer);
            engine
                .place_or_move_peer_relative(info, edge, Alignment::Center, now_ms)
                .unwrap();
            let fx = engine.handle(EngineInput::PeerConnected {
                device: DeviceId::new(peer_name),
                now_ms,
            });
            world.apply(&fx);
            world.check(&engine);
        }

        let id = |p: usize| DeviceId::new(PEERS[p]);
        for step in &steps {
            let fx = match step {
                RemoteWindowStep::Wait(ms) => {
                    now_ms += ms;
                    engine.handle(EngineInput::Tick { now_ms })
                }
                RemoteWindowStep::Connect(p) => {
                    if engine.layout().get(&id(*p)).is_none() {
                        let (info, edge) = placement(*p);
                        engine
                            .place_or_move_peer_relative(info, edge, Alignment::Center, now_ms)
                            .unwrap();
                    }
                    engine.handle(EngineInput::PeerConnected {
                        device: id(*p),
                        now_ms,
                    })
                }
                RemoteWindowStep::Heartbeat(p) => engine.handle(EngineInput::HeartbeatReceived {
                    device: id(*p),
                    now_ms,
                }),
                RemoteWindowStep::Disconnect(p) => engine.handle(EngineInput::PeerDisconnected {
                    device: id(*p),
                    now_ms,
                }),
                RemoteWindowStep::Remove(p) => engine.remove_peer_device(&id(*p), now_ms),
                RemoteWindowStep::FocusEdge(p) => engine.handle(EngineInput::FocusDevice {
                    target: id(*p),
                    now_ms,
                }),
                RemoteWindowStep::FocusLocal => engine.handle(EngineInput::FocusDevice {
                    target: DeviceId::new(LOCAL),
                    now_ms,
                }),
                RemoteWindowStep::Escape => engine.handle(EngineInput::EmergencyEscape { now_ms }),
                RemoteWindowStep::SetControl(p, kb) => {
                    engine.handle(EngineInput::SetRemoteWindowControl {
                        target: p.map(id),
                        keyboard_capture: *kb,
                        now_ms,
                    })
                }
                RemoteWindowStep::SetRelativeLock(p, locked) => {
                    engine.handle(EngineInput::SetRemoteWindowRelativeLock {
                        target: p.map(id),
                        locked: *locked,
                        now_ms,
                    })
                }
                RemoteWindowStep::PointerMove(p, x, y) => {
                    engine.handle(EngineInput::RemoteWindowPointerMove {
                        target: id(*p),
                        x_px: *x,
                        y_px: *y,
                    })
                }
                RemoteWindowStep::LocalPointerDelta(dx, dy) => {
                    engine.handle(EngineInput::RemotePointerDelta {
                        dx_px: *dx,
                        dy_px: *dy,
                        now_ms,
                    })
                }
                RemoteWindowStep::LocalMouseButton(b, down) => {
                    engine.handle(EngineInput::LocalMouseButton {
                        button: BUTTONS[*b],
                        state: if *down {
                            ButtonState::Down
                        } else {
                            ButtonState::Up
                        },
                    })
                }
                RemoteWindowStep::MouseButton(p, b, down) => {
                    engine.handle(EngineInput::RemoteWindowMouseButton {
                        target: id(*p),
                        x_px: 300.0,
                        y_px: 200.0,
                        button: BUTTONS[*b],
                        state: if *down {
                            ButtonState::Down
                        } else {
                            ButtonState::Up
                        },
                    })
                }
                RemoteWindowStep::Scroll(p, dx, dy) => {
                    engine.handle(EngineInput::RemoteWindowScroll {
                        target: id(*p),
                        x_px: 300.0,
                        y_px: 200.0,
                        dx: *dx,
                        dy: *dy,
                    })
                }
                RemoteWindowStep::Hotkey(p, kind) => {
                    let (modifiers, key) = match kind {
                        0 => (vec![KeyCode::AltLeft], KeyCode::Tab),
                        1 => (vec![KeyCode::ControlLeft, KeyCode::ShiftLeft], KeyCode::Escape),
                        _ => (Vec::new(), KeyCode::MetaLeft),
                    };
                    engine.handle(EngineInput::RemoteWindowHotkey {
                        target: id(*p),
                        modifiers,
                        key,
                    })
                }
                RemoteWindowStep::LocalKey(k, down) => engine.handle(EngineInput::LocalKey {
                    code: KEYS[*k],
                    state: if *down { KeyState::Down } else { KeyState::Up },
                    now_ms,
                }),
            };
            world.apply(&fx);
            world.check(&engine);
        }

        // Silence from every peer must release both cross-screen focus and remote window control.
        now_ms += EngineConfig::default().heartbeat_timeout_ms + 1;
        let fx = engine.handle(EngineInput::Tick { now_ms });
        world.apply(&fx);
        world.check(&engine);
        prop_assert_eq!(engine.focus().active_device.as_str(), LOCAL);
        prop_assert!(engine.remote_window_target().is_none());
        prop_assert!(!engine.remote_window_keyboard_capture());
        prop_assert!(!engine.remote_window_relative_lock());
    }
}

#[derive(Debug, Clone)]
enum UnifiedStep {
    Wait(u64),
    Connect(usize),
    Heartbeat(usize),
    Disconnect(usize),
    SetReachable(usize, bool),
    SetAsleep(usize, bool),
    WakeResult(usize, bool),
    Focus(usize),
    FocusLocal,
    Escape,
    SetWorkspaceMode(bool),
    SetCrossingMode(usize, bool),
    SetSlideOverrideFlag(bool),
    ToggleSharedLeftEdge(bool, bool),
    PromoteToSlide,
    DemoteToPhysical,
    SetControl(Option<usize>, bool),
    SetRelativeLock(Option<usize>, bool),
    Push(Edge, f32),
    RemoteDelta(f32, f32),
    Key(usize, bool),
    AltRight(bool),
    Button(usize, bool),
    RemoteButton(usize, usize, bool),
}

fn unified_step() -> impl Strategy<Value = UnifiedStep> {
    let peer = 0..PEERS.len();
    let edge = prop_oneof![
        3 => Just(Edge::Left),
        3 => Just(Edge::Right),
        1 => Just(Edge::Top),
        1 => Just(Edge::Bottom),
    ];
    prop_oneof![
        2 => (1..350u64).prop_map(UnifiedStep::Wait),
        2 => peer.clone().prop_map(UnifiedStep::Connect),
        2 => peer.clone().prop_map(UnifiedStep::Heartbeat),
        1 => peer.clone().prop_map(UnifiedStep::Disconnect),
        2 => (peer.clone(), any::<bool>()).prop_map(|(p, r)| UnifiedStep::SetReachable(p, r)),
        1 => (peer.clone(), any::<bool>()).prop_map(|(p, a)| UnifiedStep::SetAsleep(p, a)),
        1 => (peer.clone(), any::<bool>()).prop_map(|(p, ok)| UnifiedStep::WakeResult(p, ok)),
        2 => peer.clone().prop_map(UnifiedStep::Focus),
        1 => Just(UnifiedStep::FocusLocal),
        1 => Just(UnifiedStep::Escape),
        2 => any::<bool>().prop_map(UnifiedStep::SetWorkspaceMode),
        2 => (peer.clone(), any::<bool>()).prop_map(|(p, s)| UnifiedStep::SetCrossingMode(p, s)),
        2 => any::<bool>().prop_map(UnifiedStep::SetSlideOverrideFlag),
        4 => (any::<bool>(), any::<bool>()).prop_map(|(s, sl)| UnifiedStep::ToggleSharedLeftEdge(s, sl)),
        3 => Just(UnifiedStep::PromoteToSlide),
        3 => Just(UnifiedStep::DemoteToPhysical),
        3 => (prop::option::of(peer.clone()), any::<bool>())
            .prop_map(|(p, kb)| UnifiedStep::SetControl(p, kb)),
        2 => (prop::option::of(peer.clone()), any::<bool>())
            .prop_map(|(p, lock)| UnifiedStep::SetRelativeLock(p, lock)),
        5 => (edge, 0.1..0.9f32).prop_map(|(e, frac)| UnifiedStep::Push(e, frac)),
        2 => (-300.0..300.0f32, -300.0..300.0f32).prop_map(|(dx, dy)| UnifiedStep::RemoteDelta(dx, dy)),
        5 => (0..KEYS.len(), any::<bool>()).prop_map(|(k, d)| UnifiedStep::Key(k, d)),
        3 => any::<bool>().prop_map(UnifiedStep::AltRight),
        2 => (0..BUTTONS.len(), any::<bool>()).prop_map(|(b, d)| UnifiedStep::Button(b, d)),
        2 => (peer, 0..BUTTONS.len(), any::<bool>())
            .prop_map(|(p, b, d)| UnifiedStep::RemoteButton(p, b, d)),
    ]
}

#[derive(Debug, Default)]
struct UnifiedWorld {
    rw: RemoteWindowWorld,
    active_slide: Option<(String, Edge)>,
    approach_active: Option<(String, Edge, f32, f32)>,
    saved_modes: BTreeMap<String, CrossingMode>,
}

impl UnifiedWorld {
    fn apply(&mut self, effects: &[EngineEffect]) {
        self.rw.apply(effects);
        for effect in effects {
            match effect {
                EngineEffect::EdgeApproach {
                    target,
                    edge,
                    progress,
                    start_ratio,
                    end_ratio,
                    monitor_index: _,
                } => {
                    assert!((0.0..=1.0).contains(progress));
                    assert!(*start_ratio >= 0.0 && *end_ratio <= 1.0 && *end_ratio > *start_ratio);
                    if *progress == 0.0 {
                        assert_eq!(
                            self.approach_active,
                            Some((target.to_string(), *edge, *start_ratio, *end_ratio)),
                            "cleared EdgeApproach mismatch"
                        );
                        self.approach_active = None;
                    } else {
                        self.approach_active =
                            Some((target.to_string(), *edge, *start_ratio, *end_ratio));
                    }
                }
                EngineEffect::SlideFocusEntered { target, edge, .. } => {
                    assert!(
                        self.active_slide.is_none(),
                        "SlideFocusEntered({target}, {edge:?}) while {:?} active",
                        self.active_slide
                    );
                    self.active_slide = Some((target.to_string(), *edge));
                }
                EngineEffect::SlideFocusExited { target, edge, .. } => {
                    assert_eq!(
                        self.active_slide,
                        Some((target.to_string(), *edge)),
                        "SlideFocusExited mismatch"
                    );
                    self.active_slide = None;
                }
                _ => {}
            }
        }
    }

    fn check(&self, engine: &DeskEngine) {
        self.rw.check(engine);
        let engine_slide = engine.active_slide().map(|(id, e)| (id.to_string(), e));
        assert_eq!(self.active_slide, engine_slide, "active slide mismatch");
        if let Some((ref slide_id, _)) = self.active_slide {
            assert_eq!(engine.focus().active_device.as_str(), LOCAL);
            let peer = engine.peer_state(&DeviceId::new(slide_id.as_str()));
            assert!(
                peer.is_some_and(|p| p.connected || p.reachable),
                "slide active for completely offline peer {slide_id}"
            );
        }
        // Saved per-peer crossing modes must NEVER be mutated by Portable mode, modifier override,
        // portal slots, or view-mode handoffs!
        for &p in &PEERS {
            let expected = self
                .saved_modes
                .get(p)
                .copied()
                .unwrap_or(CrossingMode::Physical);
            assert_eq!(
                engine.configured_peer_crossing_mode(&DeviceId::new(p)),
                expected,
                "saved crossing mode for {p} was mutated unexpectedly"
            );
        }
    }
}

struct UnifiedSim {
    engine: DeskEngine,
    world: UnifiedWorld,
    now_ms: u64,
}

impl UnifiedSim {
    fn new() -> Self {
        let mut layout = SpaceLayout::new();
        layout
            .add_device(PlacedDevice::new(device(LOCAL, Platform::Windows), 0.0, 0.0))
            .unwrap();
        let mut cfg = EngineConfig::default();
        cfg.resistance.slide_override_modifier = Some(KeyCode::AltRight);
        let mut engine = DeskEngine::new(DeviceId::new(LOCAL), layout, cfg).unwrap();
        let mut world = UnifiedWorld::default();
        let now_ms = 0u64;

        // Place chained topology: local <-> mac (Right) <-> side (Right of mac) to exercise
        // bridge-collapse, portal splits, dormant peers, modifier overrides, and handoffs!
        let mac_info = device(PEERS[0], Platform::MacOs);
        let side_info = device(PEERS[1], Platform::Windows);
        engine
            .place_or_move_peer_relative(mac_info, Edge::Right, Alignment::Center, now_ms)
            .unwrap();
        let mac_right_x = engine
            .layout()
            .get(&DeviceId::new(PEERS[0]))
            .unwrap()
            .right_mm();
        engine
            .upsert_peer_device(PlacedDevice::new(side_info, mac_right_x, 0.0), now_ms)
            .unwrap();
        for &p in &PEERS {
            let fx = engine.handle(EngineInput::PeerConnected {
                device: DeviceId::new(p),
                now_ms,
            });
            world.apply(&fx);
            world.check(&engine);
        }
        Self {
            engine,
            world,
            now_ms,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn run(&mut self, step: &UnifiedStep) -> Vec<EngineEffect> {
        let id = |p: usize| DeviceId::new(PEERS[p]);
        let fx = match step {
            UnifiedStep::Wait(ms) => {
                self.now_ms += ms;
                self.engine.handle(EngineInput::Tick {
                    now_ms: self.now_ms,
                })
            }
            UnifiedStep::Connect(p) => self.engine.handle(EngineInput::PeerConnected {
                device: id(*p),
                now_ms: self.now_ms,
            }),
            UnifiedStep::Heartbeat(p) => self.engine.handle(EngineInput::HeartbeatReceived {
                device: id(*p),
                now_ms: self.now_ms,
            }),
            UnifiedStep::Disconnect(p) => self.engine.handle(EngineInput::PeerDisconnected {
                device: id(*p),
                now_ms: self.now_ms,
            }),
            UnifiedStep::SetReachable(p, r) => self.engine.handle(EngineInput::SetPeerReachable {
                device: id(*p),
                reachable: *r,
            }),
            UnifiedStep::SetAsleep(p, a) => {
                self.engine.set_screen_asleep(&id(*p), *a);
                Vec::new()
            }
            UnifiedStep::WakeResult(p, awake) => {
                self.engine.handle(EngineInput::WakeDisplayResult {
                    device: id(*p),
                    result: WakeDisplayResult {
                        request_id: 1,
                        awake: *awake,
                        screen_locked: *awake,
                        error: (!*awake).then(|| "busy".to_owned()),
                    },
                    now_ms: self.now_ms,
                })
            }
            UnifiedStep::Focus(p) => self.engine.handle(EngineInput::FocusDevice {
                target: id(*p),
                now_ms: self.now_ms,
            }),
            UnifiedStep::FocusLocal => self.engine.handle(EngineInput::FocusDevice {
                target: DeviceId::new(LOCAL),
                now_ms: self.now_ms,
            }),
            UnifiedStep::Escape => self.engine.handle(EngineInput::EmergencyEscape {
                now_ms: self.now_ms,
            }),
            UnifiedStep::SetWorkspaceMode(portable) => {
                self.engine
                    .handle(EngineInput::SetWorkspaceMode(if *portable {
                        WorkspaceMode::Portable
                    } else {
                        WorkspaceMode::Desk
                    }))
            }
            UnifiedStep::SetCrossingMode(p, slide) => {
                let mode = if *slide {
                    CrossingMode::SlideScreen
                } else {
                    CrossingMode::Physical
                };
                self.world.saved_modes.insert(PEERS[*p].to_owned(), mode);
                self.engine.handle(EngineInput::SetPeerCrossingMode {
                    device: id(*p),
                    mode,
                })
            }
            UnifiedStep::SetSlideOverrideFlag(active) => self
                .engine
                .handle(EngineInput::SetSlideOverrideActive { active: *active }),
            UnifiedStep::ToggleSharedLeftEdge(stack_left, slide) => {
                let mut out = Vec::new();
                let local_rect = self.engine.layout().get(&DeviceId::new(LOCAL)).cloned();
                if let Some(local) = local_rect {
                    let lh = local.info.display.physical_height_mm;
                    let lw = local.info.display.physical_width_mm;
                    if *stack_left {
                        // Place both peers along local's Left edge in non-overlapping 2D segments.
                        if let Some(p0) = self.engine.layout().get(&id(0)).cloned() {
                            let _ = self.engine.update_device_position(
                                &id(0),
                                -p0.info.display.physical_width_mm,
                                lh * 0.5 - p0.info.display.physical_height_mm,
                            );
                        }
                        if let Some(p1) = self.engine.layout().get(&id(1)).cloned() {
                            let _ = self.engine.update_device_position(
                                &id(1),
                                -p1.info.display.physical_width_mm,
                                lh * 0.5,
                            );
                        }
                        if *slide {
                            for (p, peer_name) in PEERS.iter().enumerate() {
                                self.world
                                    .saved_modes
                                    .insert((*peer_name).to_owned(), CrossingMode::SlideScreen);
                                out.extend(self.engine.handle(EngineInput::SetPeerCrossingMode {
                                    device: id(p),
                                    mode: CrossingMode::SlideScreen,
                                }));
                            }
                        }
                    } else {
                        // Restore chained Right topology: local <-> p0 <-> p1.
                        let _ = self.engine.update_device_position(&id(0), lw, 0.0);
                        let p0_right = self
                            .engine
                            .layout()
                            .get(&id(0))
                            .map_or(lw * 2.0, PlacedDevice::right_mm);
                        let _ = self.engine.update_device_position(&id(1), p0_right, 0.0);
                    }
                }
                out
            }
            UnifiedStep::PromoteToSlide => self.engine.handle(EngineInput::PromotePhysicalToSlide {
                edge: None,
                now_ms: self.now_ms,
            }),
            UnifiedStep::DemoteToPhysical => {
                self.engine.handle(EngineInput::DemoteSlideToPhysical {
                    entry_x_px: None,
                    entry_y_px: None,
                    now_ms: self.now_ms,
                })
            }
            UnifiedStep::SetControl(p, kb) => {
                self.engine.handle(EngineInput::SetRemoteWindowControl {
                    target: p.map(id),
                    keyboard_capture: *kb,
                    now_ms: self.now_ms,
                })
            }
            UnifiedStep::SetRelativeLock(p, locked) => {
                self.engine
                    .handle(EngineInput::SetRemoteWindowRelativeLock {
                        target: p.map(id),
                        locked: *locked,
                        now_ms: self.now_ms,
                    })
            }
            UnifiedStep::Push(edge, frac) => {
                let (x_px, y_px, dx_px, dy_px) = match edge {
                    Edge::Left => (0.0, 1080.0 * frac, -250.0, 0.0),
                    Edge::Right => (1919.0, 1080.0 * frac, 250.0, 0.0),
                    Edge::Top => (1920.0 * frac, 0.0, 0.0, -250.0),
                    Edge::Bottom => (1920.0 * frac, 1079.0, 0.0, 250.0),
                };
                self.engine.handle(EngineInput::LocalPointerMove {
                    x_px,
                    y_px,
                    dx_px,
                    dy_px,
                    now_ms: self.now_ms,
                })
            }
            UnifiedStep::RemoteDelta(dx, dy) => self.engine.handle(EngineInput::RemotePointerDelta {
                dx_px: *dx,
                dy_px: *dy,
                now_ms: self.now_ms,
            }),
            UnifiedStep::Key(k, down) => self.engine.handle(EngineInput::LocalKey {
                code: KEYS[*k],
                state: if *down { KeyState::Down } else { KeyState::Up },
                now_ms: self.now_ms,
            }),
            UnifiedStep::AltRight(down) => self.engine.handle(EngineInput::LocalKey {
                code: KeyCode::AltRight,
                state: if *down { KeyState::Down } else { KeyState::Up },
                now_ms: self.now_ms,
            }),
            UnifiedStep::Button(b, down) => self.engine.handle(EngineInput::LocalMouseButton {
                button: BUTTONS[*b],
                state: if *down {
                    ButtonState::Down
                } else {
                    ButtonState::Up
                },
            }),
            UnifiedStep::RemoteButton(p, b, down) => {
                self.engine.handle(EngineInput::RemoteWindowMouseButton {
                    target: id(*p),
                    x_px: 300.0,
                    y_px: 200.0,
                    button: BUTTONS[*b],
                    state: if *down {
                        ButtonState::Down
                    } else {
                        ButtonState::Up
                    },
                })
            }
        };
        self.world.apply(&fx);
        self.world.check(&self.engine);
        fx
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1_500, ..ProptestConfig::default() })]

    #[test]
    fn unified_workspace_modes_handoffs_overrides_and_dormant_peers_never_strand_keys(
        steps in prop::collection::vec(unified_step(), 1..80)
    ) {
        let mut sim = UnifiedSim::new();
        for step in &steps {
            let _ = sim.run(step);
        }

        // Emergency escape + heartbeat silence must always reclaim local focus with zero stuck keys.
        let _ = sim.run(&UnifiedStep::Escape);
        let _ = sim.run(&UnifiedStep::Wait(
            EngineConfig::default().heartbeat_timeout_ms + 1,
        ));
        prop_assert_eq!(sim.engine.focus().active_device.as_str(), LOCAL);
        prop_assert!(sim.engine.active_slide().is_none());
        prop_assert!(sim.engine.remote_window_target().is_none());
        prop_assert!(sim.engine.remote_held_keys().is_empty());
        prop_assert!(sim.engine.remote_window_held_keys().is_empty());
        prop_assert!(sim.engine.remote_held_buttons().is_empty());
        prop_assert!(sim.engine.remote_window_held_buttons().is_empty());
    }
}

/// Guards `unified_step()` generator coverage so the unified proptest genuinely hits handoffs,
/// modifier overrides, portal splits, dormant WAN peers, remote wake, and offline bridge-collapse.
#[test]
fn unified_random_steps_reach_all_new_workspace_states() {
    use proptest::{strategy::ValueTree, test_runner::TestRunner};

    let mut runner = TestRunner::deterministic();
    let mut promotions = 0u32;
    let mut demotions = 0u32;
    let mut dormant_slides = 0u32;
    let mut wakes = 0u32;
    let mut portal_approaches = 0u32;
    let mut modifier_override_slides = 0u32;
    let mut bridged_crossings = 0u32;

    for _ in 0..500 {
        let steps = prop::collection::vec(unified_step(), 1..80)
            .new_tree(&mut runner)
            .unwrap()
            .current();
        let mut sim = UnifiedSim::new();
        for step in &steps {
            let mac_offline_before = !sim
                .engine
                .peer_state(&DeviceId::new(PEERS[0]))
                .is_some_and(|p| p.connected);
            let override_active = sim.engine.is_slide_override_active();
            let desk_mode = sim.engine.workspace_mode() == WorkspaceMode::Desk;
            let fx = sim.run(step);
            for eff in &fx {
                match eff {
                    EngineEffect::ViewModeHandoff {
                        from: CrossingMode::Physical,
                        to: CrossingMode::SlideScreen,
                        ..
                    } => promotions += 1,
                    EngineEffect::ViewModeHandoff {
                        from: CrossingMode::SlideScreen,
                        to: CrossingMode::Physical,
                        ..
                    } => demotions += 1,
                    EngineEffect::SlideFocusEntered {
                        target,
                        edge,
                        needs_connect,
                        ..
                    } => {
                        if *needs_connect {
                            dormant_slides += 1;
                        }
                        if mac_offline_before
                            && *edge == Edge::Right
                            && target.as_str() == PEERS[1]
                        {
                            bridged_crossings += 1;
                        }
                        if desk_mode
                            && override_active
                            && sim.engine.configured_peer_crossing_mode(target)
                                == CrossingMode::Physical
                            && !*needs_connect
                        {
                            modifier_override_slides += 1;
                        }
                    }
                    EngineEffect::RequestDisplayWake { .. } => wakes += 1,
                    EngineEffect::EdgeApproach {
                        start_ratio,
                        end_ratio,
                        progress,
                        ..
                    } if *progress > 0.0 && (*end_ratio - *start_ratio) < 0.9 => {
                        portal_approaches += 1;
                    }
                    EngineEffect::FocusChanged(state)
                        if mac_offline_before
                            && matches!(step, UnifiedStep::Push(Edge::Right, _))
                            && state.active_device.as_str() == PEERS[1] =>
                    {
                        bridged_crossings += 1;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(promotions > 20, "promotions={promotions}");
    assert!(demotions > 20, "demotions={demotions}");
    assert!(dormant_slides > 20, "dormant_slides={dormant_slides}");
    assert!(wakes > 20, "wakes={wakes}");
    assert!(portal_approaches > 20, "portal_approaches={portal_approaches}");
    assert!(
        modifier_override_slides > 5,
        "modifier_override_slides={modifier_override_slides}"
    );
    assert!(bridged_crossings > 5, "bridged_crossings={bridged_crossings}");
}
