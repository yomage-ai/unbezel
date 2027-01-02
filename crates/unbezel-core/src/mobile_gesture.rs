//! Pure, deterministic UU-style full-screen mobile remote gesture state machine.
//!
//! Zero async runtime, zero OS/UI dependencies, and `#![forbid(unsafe_code)]` compliant so the
//! entire touch-to-remote-input state space is exhaustively verified against
//! `formal/usp/MobileGesture.tla` (840 TLC transitions).
//!
//! # Formal Invariants (`formal/usp/MobileGesture.tla`)
//! - `SingleActiveGesture`: At most one gesture state is active at any instant.
//! - `ZeroStuckButtonsOnInterrupt`: Every external interrupt (`SwitchMode`, `AppBackground`,
//!   `ControlEvicted`, `TargetSwitch`, `KeyboardToggle`) and `set_view_only(true)` atomically
//!   emits paired `Up` actions for all held mouse buttons and active sticky modifiers.
//! - `DragAlwaysPaired`: `drag_open` holds if and only if `state` is `LeftDrag` or `DragLocked`,
//!   always implies `left_down == true`, and returns to `false` with a paired left-button `Up`.
//! - `ViewOnlyBlocksMutation`: When `view_only == true`, only local viewport zoom/pan and monitor
//!   view gestures are permitted; zero remote clicks, drags, scrolls, or key mutations are emitted.

use unbezel_proto::{KeyCode, MouseButton};

/// Two-finger disambiguation window (milliseconds) separating pinch-to-zoom, two-finger scroll,
/// and two-finger right-click tap.
pub const DISAMBIG_WINDOW_MS: u64 = 80;

/// Minimum local GPU viewport zoom factor (`1.0x`, unzoomed).
pub const MIN_VIEWPORT_ZOOM: f32 = 1.0;

/// Maximum local GPU viewport zoom factor (`4.0x`).
pub const MAX_VIEWPORT_ZOOM: f32 = 4.0;

/// Relative inter-finger distance change ratio (`8%`) that resolves `PendingDisambig` into
/// `PinchZoom` when spread dominates centroid travel.
pub const PINCH_SPREAD_RATIO_THRESHOLD: f32 = 0.08;

/// Two-finger centroid displacement (logical pixels) that resolves `PendingDisambig` into
/// `TwoFingerScroll` when finger spread remains stable.
pub const SCROLL_CENTROID_THRESHOLD_PX: f32 = 8.0;

/// Three-finger horizontal swipe distance (logical pixels) required to switch remote monitor.
pub const THREE_FINGER_SWIPE_THRESHOLD_PX: f32 = 42.0;

/// Default hold duration (ms) for Pointer-mode long-press-to-drag.
pub const POINTER_LONG_PRESS_DRAG_MS: u64 = 320;

/// Default hold duration (ms) for DirectTouch-mode stationary long-press right-click.
pub const DIRECT_LONG_PRESS_RIGHT_CLICK_MS: u64 = 450;

/// Maximum interval (ms) between taps for double-tap-and-hold drag in Pointer mode.
pub const DOUBLE_TAP_WINDOW_MS: u64 = 280;

/// Full-screen mobile remote interaction mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GestureMode {
    /// Default UU-style full-screen virtual mouse emulation (relative pointer deltas).
    #[default]
    Pointer,
    /// Direct-touch absolute coordinate interaction.
    DirectTouch,
}

impl GestureMode {
    /// Maps the interaction mode to `MobileGesture.tla`'s `mode` encoding (`0` / `1`).
    #[must_use]
    pub const fn tlc_code(self) -> u8 {
        match self {
            Self::Pointer => 0,
            Self::DirectTouch => 1,
        }
    }

    /// Returns the opposite interaction mode.
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Pointer => Self::DirectTouch,
            Self::DirectTouch => Self::Pointer,
        }
    }
}

/// Mutually exclusive active gesture state (`SingleActiveGesture`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GestureState {
    #[default]
    Idle,
    /// 80 ms two-finger disambiguation window (spread-rate vs centroid displacement).
    PendingDisambig,
    /// Single-finger pointer movement (or local viewport pan when `view_only` is enabled).
    PointerMove,
    /// Active left-button drag (long-press-drag, double-tap-hold-drag, or direct-touch short drag).
    LeftDrag,
    /// Locked left-button drag that persists across finger lifts until [`MobileGestureMachine::end_drag`].
    DragLocked,
    /// Two-finger remote scrolling.
    TwoFingerScroll,
    /// Two-finger local GPU pinch-to-zoom (`1.0x..=4.0x`).
    PinchZoom,
    /// Right-click gesture (two-finger tap, 1-finger hold + 2nd-finger tap, or direct long-press).
    RightClick,
    /// Three-finger horizontal swipe (switch remote monitor) or three-finger tap (toggle keyboard).
    ThreeFingerSwitch,
}

impl GestureState {
    /// Maps the active gesture state to `MobileGesture.tla`'s `GCode(gestures)` encoding (`0..=8`).
    #[must_use]
    pub const fn tlc_code(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::PendingDisambig => 1,
            Self::PointerMove => 2,
            Self::LeftDrag => 3,
            Self::DragLocked => 4,
            Self::TwoFingerScroll => 5,
            Self::PinchZoom => 6,
            Self::RightClick => 7,
            Self::ThreeFingerSwitch => 8,
        }
    }
}

/// External interrupts that must atomically clear active gestures, held buttons, and sticky mods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GestureInterrupt {
    /// User toggled between `GestureMode::Pointer` and `GestureMode::DirectTouch`.
    SwitchMode,
    /// Mobile application moved to background / resigned active.
    AppBackground,
    /// Remote host preempted or revoked the control lease (`ControlBusy`).
    ControlEvicted,
    /// User switched the target host or remote display.
    TargetSwitch,
    /// Soft keyboard visibility toggled.
    KeyboardToggle,
}

/// Monitor switch direction emitted by a three-finger horizontal swipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorSwitchDirection {
    Previous,
    Next,
}

/// Bitmask of sticky modifier keys latched on the mobile quick bar.
///
/// Guarantees deterministic ordering on release (`ControlLeft`, `AltLeft`, `ShiftLeft`, `MetaLeft`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StickyModifiers {
    bits: u8,
}

impl StickyModifiers {
    pub const CTRL: u8 = 1 << 0;
    pub const ALT: u8 = 1 << 1;
    pub const SHIFT: u8 = 1 << 2;
    pub const META: u8 = 1 << 3;

    const ORDERED: [(u8, KeyCode); 4] = [
        (Self::CTRL, KeyCode::ControlLeft),
        (Self::ALT, KeyCode::AltLeft),
        (Self::SHIFT, KeyCode::ShiftLeft),
        (Self::META, KeyCode::MetaLeft),
    ];

    /// Maps supported modifier key codes (left or right) to canonical bit and left-side key code.
    #[must_use]
    pub const fn canonical_bit(code: KeyCode) -> Option<(u8, KeyCode)> {
        match code {
            KeyCode::ControlLeft | KeyCode::ControlRight => {
                Some((Self::CTRL, KeyCode::ControlLeft))
            }
            KeyCode::AltLeft | KeyCode::AltRight => Some((Self::ALT, KeyCode::AltLeft)),
            KeyCode::ShiftLeft | KeyCode::ShiftRight => Some((Self::SHIFT, KeyCode::ShiftLeft)),
            KeyCode::MetaLeft | KeyCode::MetaRight => Some((Self::META, KeyCode::MetaLeft)),
            _ => None,
        }
    }

    /// Raw modifier bitmask (`CTRL | ALT | SHIFT | META`).
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.bits
    }

    /// Returns `true` when no sticky modifier is currently latched.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.bits == 0
    }

    /// Returns `true` when `code`'s modifier group is latched.
    #[must_use]
    pub const fn contains(self, code: KeyCode) -> bool {
        match Self::canonical_bit(code) {
            Some((bit, _)) => (self.bits & bit) != 0,
            None => false,
        }
    }

    /// Toggles `code`'s canonical modifier bit and returns `(canonical_key, now_down)`.
    pub fn toggle(&mut self, code: KeyCode) -> Option<(KeyCode, bool)> {
        let (bit, canonical) = Self::canonical_bit(code)?;
        let now_down = (self.bits & bit) == 0;
        if now_down {
            self.bits |= bit;
        } else {
            self.bits &= !bit;
        }
        Some((canonical, now_down))
    }

    /// Clears all latched sticky modifiers and returns their canonical key codes in order.
    pub fn clear_all(&mut self) -> Vec<KeyCode> {
        let mut released = Vec::new();
        for (bit, code) in Self::ORDERED {
            if (self.bits & bit) != 0 {
                released.push(code);
            }
        }
        self.bits = 0;
        released
    }
}

/// Deterministic action emitted by [`MobileGestureMachine`].
#[derive(Debug, Clone, PartialEq)]
pub enum GestureAction {
    /// Relative mouse delta in `GestureMode::Pointer`.
    PointerDelta { dx: f32, dy: f32 },
    /// Absolute pointer move in `GestureMode::DirectTouch`.
    PointerMoveAbsolute { x_px: f32, y_px: f32 },
    /// Remote mouse button press or release.
    MouseButton { button: MouseButton, down: bool },
    /// Two-finger remote scroll delta.
    Scroll { dx: f32, dy: f32 },
    /// Remote sticky modifier press or release.
    Key { code: KeyCode, down: bool },
    /// Explicit remote modifier bitmask synchronization.
    ModifierSync { mask: u8 },
    /// Local GPU viewport zoom change (`1.0..=4.0`), allowed even in `view_only`.
    ViewportZoom {
        zoom: f32,
        focus_x: f32,
        focus_y: f32,
    },
    /// Local GPU viewport pan (used when zoomed or in `view_only`), never mutates remote host.
    ViewportPan { dx: f32, dy: f32 },
    /// Switch active remote display (three-finger horizontal swipe).
    SwitchMonitor { direction: MonitorSwitchDirection },
    /// Toggle local soft keyboard (three-finger tap).
    ToggleSoftKeyboard,
    /// Notification that `GestureMode` changed.
    ModeChanged { mode: GestureMode },
    /// Notification that `view_only` changed.
    ViewOnlyChanged { view_only: bool },
    /// Notification that an external interrupt atomically cleared gesture state.
    InterruptCleared { interrupt: GestureInterrupt },
}

impl GestureAction {
    /// Returns `true` if this action transmits any input event to the remote host.
    #[must_use]
    pub const fn is_remote_input(&self) -> bool {
        matches!(
            self,
            Self::PointerDelta { .. }
                | Self::PointerMoveAbsolute { .. }
                | Self::MouseButton { .. }
                | Self::Scroll { .. }
                | Self::Key { .. }
                | Self::ModifierSync { .. }
        )
    }

    /// Returns `true` if this action mutates remote state (presses, clicks, scrolls, moves, or
    /// sets non-zero modifiers) rather than releasing already-held inputs.
    #[must_use]
    pub const fn is_remote_mutation(&self) -> bool {
        match self {
            Self::PointerDelta { .. } | Self::PointerMoveAbsolute { .. } | Self::Scroll { .. } => {
                true
            }
            Self::MouseButton { down, .. } | Self::Key { down, .. } => *down,
            Self::ModifierSync { mask } => *mask != 0,
            Self::ViewportZoom { .. }
            | Self::ViewportPan { .. }
            | Self::SwitchMonitor { .. }
            | Self::ToggleSoftKeyboard
            | Self::ModeChanged { .. }
            | Self::ViewOnlyChanged { .. }
            | Self::InterruptCleared { .. } => false,
        }
    }
}

/// Configurable thresholds for [`MobileGestureMachine`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GestureConfig {
    pub disambig_window_ms: u64,
    pub min_zoom: f32,
    pub max_zoom: f32,
    pub pinch_spread_ratio_threshold: f32,
    pub scroll_centroid_threshold_px: f32,
    pub three_finger_swipe_threshold_px: f32,
    pub pointer_long_press_drag_ms: u64,
    pub direct_long_press_right_click_ms: u64,
    pub double_tap_window_ms: u64,
}

impl Default for GestureConfig {
    fn default() -> Self {
        Self {
            disambig_window_ms: DISAMBIG_WINDOW_MS,
            min_zoom: MIN_VIEWPORT_ZOOM,
            max_zoom: MAX_VIEWPORT_ZOOM,
            pinch_spread_ratio_threshold: PINCH_SPREAD_RATIO_THRESHOLD,
            scroll_centroid_threshold_px: SCROLL_CENTROID_THRESHOLD_PX,
            three_finger_swipe_threshold_px: THREE_FINGER_SWIPE_THRESHOLD_PX,
            pointer_long_press_drag_ms: POINTER_LONG_PRESS_DRAG_MS,
            direct_long_press_right_click_ms: DIRECT_LONG_PRESS_RIGHT_CLICK_MS,
            double_tap_window_ms: DOUBLE_TAP_WINDOW_MS,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct DisambigAnchor {
    started_ms: u64,
    centroid: (f32, f32),
    initial_distance: f32,
}

/// Pure, deterministic mobile full-screen remote gesture state machine.
#[derive(Debug, Clone)]
pub struct MobileGestureMachine {
    config: GestureConfig,
    mode: GestureMode,
    view_only: bool,
    state: GestureState,
    left_down: bool,
    right_down: bool,
    sticky_mods: StickyModifiers,
    drag_open: bool,
    viewport_zoom: f32,
    disambig: Option<DisambigAnchor>,
}

impl Default for MobileGestureMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl MobileGestureMachine {
    /// Creates a new gesture machine in default `GestureMode::Pointer`, `Idle`, `1.0x` zoom,
    /// `view_only = false`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(GestureConfig::default())
    }

    /// Creates a new gesture machine with custom disambiguation/zoom thresholds.
    #[must_use]
    pub fn with_config(config: GestureConfig) -> Self {
        let min_zoom = if config.min_zoom.is_finite() && config.min_zoom >= 1.0 {
            config.min_zoom
        } else {
            MIN_VIEWPORT_ZOOM
        };
        let max_zoom = if config.max_zoom.is_finite() && config.max_zoom >= min_zoom {
            config.max_zoom
        } else {
            MAX_VIEWPORT_ZOOM.max(min_zoom)
        };
        Self {
            config: GestureConfig {
                min_zoom,
                max_zoom,
                ..config
            },
            mode: GestureMode::Pointer,
            view_only: false,
            state: GestureState::Idle,
            left_down: false,
            right_down: false,
            sticky_mods: StickyModifiers::default(),
            drag_open: false,
            viewport_zoom: min_zoom,
            disambig: None,
        }
    }

    /// Current interaction mode (`Pointer` default vs `DirectTouch`).
    #[must_use]
    pub const fn mode(&self) -> GestureMode {
        self.mode
    }

    /// Whether remote mutations are gated off (`ViewOnlyBlocksMutation`).
    #[must_use]
    pub const fn view_only(&self) -> bool {
        self.view_only
    }

    /// Single mutually exclusive active gesture state (`SingleActiveGesture`).
    #[must_use]
    pub const fn state(&self) -> GestureState {
        self.state
    }

    /// Whether remote left mouse button is currently held down.
    #[must_use]
    pub const fn left_down(&self) -> bool {
        self.left_down
    }

    /// Whether remote right mouse button is currently held down.
    #[must_use]
    pub const fn right_down(&self) -> bool {
        self.right_down
    }

    /// Active remote mouse buttons currently held down.
    #[must_use]
    pub fn held_buttons(&self) -> Vec<MouseButton> {
        let mut buttons = Vec::with_capacity(2);
        if self.left_down {
            buttons.push(MouseButton::Left);
        }
        if self.right_down {
            buttons.push(MouseButton::Right);
        }
        buttons
    }

    /// Latched sticky modifiers bitmask.
    #[must_use]
    pub const fn sticky_modifiers(&self) -> StickyModifiers {
        self.sticky_mods
    }

    /// Returns `true` when at least one sticky modifier is latched.
    #[must_use]
    pub const fn has_sticky_modifiers(&self) -> bool {
        !self.sticky_mods.is_empty()
    }

    /// Whether an active left drag (`LeftDrag` or `DragLocked`) is open (`DragAlwaysPaired`).
    #[must_use]
    pub const fn drag_open(&self) -> bool {
        self.drag_open
    }

    /// Current clamped GPU viewport zoom factor (`1.0x..=4.0x`).
    #[must_use]
    pub const fn viewport_zoom(&self) -> f32 {
        self.viewport_zoom
    }

    /// Returns `true` when local viewport zoom is above `1.0x`.
    #[must_use]
    pub fn is_zoomed(&self) -> bool {
        self.viewport_zoom > self.config.min_zoom + 0.001
    }

    /// Starts or continues single-finger pointer motion (`MobileGesture.tla` op 1).
    ///
    /// - In `view_only` mode, never emits remote pointer deltas; emits local `ViewportPan` instead.
    /// - Outside `Idle` / `PointerMove`, ignored to preserve `SingleActiveGesture`.
    pub fn start_pointer_move(&mut self, dx: f32, dy: f32) -> Vec<GestureAction> {
        if !matches!(self.state, GestureState::Idle | GestureState::PointerMove) {
            return Vec::new();
        }
        self.state = GestureState::PointerMove;
        self.disambig = None;
        if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
            return Vec::new();
        }
        if self.view_only {
            return vec![GestureAction::ViewportPan { dx, dy }];
        }
        match self.mode {
            GestureMode::Pointer => vec![GestureAction::PointerDelta { dx, dy }],
            GestureMode::DirectTouch => {
                vec![GestureAction::PointerMoveAbsolute { x_px: dx, y_px: dy }]
            }
        }
    }

    /// Emits direct-touch absolute pointer movement when in `DirectTouch` mode and not `view_only`.
    pub fn update_direct_touch(&mut self, x_px: f32, y_px: f32) -> Vec<GestureAction> {
        if self.mode != GestureMode::DirectTouch {
            return Vec::new();
        }
        if !matches!(self.state, GestureState::Idle | GestureState::PointerMove) {
            return Vec::new();
        }
        self.state = GestureState::PointerMove;
        self.disambig = None;
        if self.view_only || !x_px.is_finite() || !y_px.is_finite() {
            return Vec::new();
        }
        vec![GestureAction::PointerMoveAbsolute { x_px, y_px }]
    }

    /// Enters the 80 ms two-finger disambiguation window (`MobileGesture.tla` op 2).
    pub fn start_two_finger_disambig(&mut self, now_ms: u64) -> Vec<GestureAction> {
        self.begin_two_finger_disambig((0.0, 0.0), (100.0, 0.0), now_ms)
    }

    /// Enters the 80 ms two-finger disambiguation window with concrete touch anchor coordinates.
    pub fn begin_two_finger_disambig(
        &mut self,
        first: (f32, f32),
        second: (f32, f32),
        now_ms: u64,
    ) -> Vec<GestureAction> {
        if !matches!(self.state, GestureState::Idle | GestureState::PointerMove) {
            return Vec::new();
        }
        self.state = GestureState::PendingDisambig;
        let centroid = midpoint(first, second);
        let initial_distance = distance(first, second).max(1.0);
        self.disambig = Some(DisambigAnchor {
            started_ms: now_ms,
            centroid,
            initial_distance,
        });
        Vec::new()
    }

    /// Feeds two-finger touch samples during the 80 ms disambiguation window, deterministically
    /// classifying inter-finger spread rate vs centroid travel into `PinchZoom` or `TwoFingerScroll`.
    pub fn update_two_finger_disambig(
        &mut self,
        first: (f32, f32),
        second: (f32, f32),
        now_ms: u64,
    ) -> Vec<GestureAction> {
        if self.state != GestureState::PendingDisambig {
            return Vec::new();
        }
        let Some(anchor) = self.disambig else {
            return Vec::new();
        };
        let cur_centroid = midpoint(first, second);
        let cur_distance = distance(first, second).max(1.0);
        let spread_delta = (cur_distance - anchor.initial_distance).abs();
        let spread_ratio = spread_delta / anchor.initial_distance.max(24.0);
        let dx = cur_centroid.0 - anchor.centroid.0;
        let dy = cur_centroid.1 - anchor.centroid.1;
        let centroid_dist = (dx * dx + dy * dy).sqrt();
        let elapsed = now_ms.saturating_sub(anchor.started_ms);

        // Spread rate dominates centroid displacement -> PinchZoom (allowed in view_only).
        if spread_ratio >= self.config.pinch_spread_ratio_threshold
            && spread_delta > centroid_dist * 0.65
        {
            let target_zoom = self.viewport_zoom * (cur_distance / anchor.initial_distance);
            return self.resolve_pinch_zoom(target_zoom, cur_centroid.0, cur_centroid.1);
        }

        // Centroid displacement dominates with stable spread -> TwoFingerScroll (blocked in view_only).
        if centroid_dist >= self.config.scroll_centroid_threshold_px
            && spread_ratio < self.config.pinch_spread_ratio_threshold
        {
            if self.view_only {
                return vec![GestureAction::ViewportPan { dx, dy }];
            }
            return self.resolve_two_finger_scroll(dx, dy);
        }

        // After the 80 ms disambiguation deadline, break close ties deterministically.
        if elapsed >= self.config.disambig_window_ms {
            if spread_delta > centroid_dist && spread_delta > 2.0 {
                let target_zoom = self.viewport_zoom * (cur_distance / anchor.initial_distance);
                return self.resolve_pinch_zoom(target_zoom, cur_centroid.0, cur_centroid.1);
            }
            if centroid_dist > 2.0 {
                if self.view_only {
                    return vec![GestureAction::ViewportPan { dx, dy }];
                }
                return self.resolve_two_finger_scroll(dx, dy);
            }
        }
        Vec::new()
    }

    /// Resolves `PendingDisambig` into `TwoFingerScroll` (`MobileGesture.tla` op 3).
    ///
    /// Blocked in `view_only` mode (`ViewOnlyBlocksMutation`).
    pub fn resolve_two_finger_scroll(&mut self, dx: f32, dy: f32) -> Vec<GestureAction> {
        if self.state != GestureState::PendingDisambig || self.view_only {
            return Vec::new();
        }
        self.state = GestureState::TwoFingerScroll;
        self.disambig = None;
        if dx.is_finite() && dy.is_finite() && (dx != 0.0 || dy != 0.0) {
            vec![GestureAction::Scroll { dx, dy }]
        } else {
            Vec::new()
        }
    }

    /// Continues an active `TwoFingerScroll` gesture.
    pub fn update_two_finger_scroll(&mut self, dx: f32, dy: f32) -> Vec<GestureAction> {
        if self.state != GestureState::TwoFingerScroll || self.view_only {
            return Vec::new();
        }
        if dx.is_finite() && dy.is_finite() && (dx != 0.0 || dy != 0.0) {
            vec![GestureAction::Scroll { dx, dy }]
        } else {
            Vec::new()
        }
    }

    /// Resolves `PendingDisambig` into `PinchZoom` (`MobileGesture.tla` op 4).
    ///
    /// Permitted in both control and `view_only` modes; zoom is strictly clamped to `1.0x..=4.0x`.
    pub fn resolve_pinch_zoom(
        &mut self,
        target_zoom: f32,
        focus_x: f32,
        focus_y: f32,
    ) -> Vec<GestureAction> {
        if self.state != GestureState::PendingDisambig {
            return Vec::new();
        }
        self.state = GestureState::PinchZoom;
        self.disambig = None;
        self.apply_zoom(target_zoom, focus_x, focus_y)
    }

    /// Updates zoom factor while already in `PinchZoom`.
    pub fn update_pinch_zoom(
        &mut self,
        target_zoom: f32,
        focus_x: f32,
        focus_y: f32,
    ) -> Vec<GestureAction> {
        if self.state != GestureState::PinchZoom {
            return Vec::new();
        }
        self.apply_zoom(target_zoom, focus_x, focus_y)
    }

    fn apply_zoom(&mut self, target_zoom: f32, focus_x: f32, focus_y: f32) -> Vec<GestureAction> {
        let zoom = if target_zoom.is_finite() {
            target_zoom.clamp(self.config.min_zoom, self.config.max_zoom)
        } else {
            self.viewport_zoom
        };
        let fx = if focus_x.is_finite() { focus_x } else { 0.5 };
        let fy = if focus_y.is_finite() { focus_y } else { 0.5 };
        self.viewport_zoom = zoom;
        vec![GestureAction::ViewportZoom {
            zoom,
            focus_x: fx,
            focus_y: fy,
        }]
    }

    /// Resolves `PendingDisambig` into `RightClick` (`MobileGesture.tla` op 5).
    ///
    /// Covers two-finger tap, 1-finger hold + 2nd-finger tap, and direct-touch stationary
    /// long-press. Blocked in `view_only` mode (`ViewOnlyBlocksMutation`).
    pub fn resolve_right_click(&mut self) -> Vec<GestureAction> {
        if self.state != GestureState::PendingDisambig || self.view_only {
            return Vec::new();
        }
        self.state = GestureState::RightClick;
        self.disambig = None;
        self.right_down = true;
        vec![GestureAction::MouseButton {
            button: MouseButton::Right,
            down: true,
        }]
    }

    /// Convenience helper for direct-touch stationary long-press right-click (`>= 450 ms`).
    pub fn direct_touch_long_press_right_click(&mut self, held_ms: u64) -> Vec<GestureAction> {
        if self.mode != GestureMode::DirectTouch
            || self.view_only
            || held_ms < self.config.direct_long_press_right_click_ms
            || !matches!(self.state, GestureState::Idle | GestureState::PointerMove)
        {
            return Vec::new();
        }
        self.state = GestureState::RightClick;
        self.disambig = None;
        self.right_down = true;
        vec![GestureAction::MouseButton {
            button: MouseButton::Right,
            down: true,
        }]
    }

    /// Starts a paired left-button drag (`MobileGesture.tla` op 6).
    ///
    /// Covers Pointer-mode long-press-drag / double-tap-hold-drag and `DirectTouch` short-press drag.
    /// Blocked in `view_only` mode (`ViewOnlyBlocksMutation`).
    pub fn start_left_drag(&mut self) -> Vec<GestureAction> {
        if !matches!(self.state, GestureState::Idle | GestureState::PointerMove) || self.view_only {
            return Vec::new();
        }
        self.state = GestureState::LeftDrag;
        self.disambig = None;
        self.left_down = true;
        self.drag_open = true;
        vec![GestureAction::MouseButton {
            button: MouseButton::Left,
            down: true,
        }]
    }

    /// Emits pointer motion while holding an open `LeftDrag` or `DragLocked` drag.
    pub fn update_drag_motion(&mut self, dx_or_x: f32, dy_or_y: f32) -> Vec<GestureAction> {
        if !matches!(
            self.state,
            GestureState::LeftDrag | GestureState::DragLocked
        ) || self.view_only
            || !self.drag_open
            || !dx_or_x.is_finite()
            || !dy_or_y.is_finite()
        {
            return Vec::new();
        }
        match self.mode {
            GestureMode::Pointer => {
                if dx_or_x == 0.0 && dy_or_y == 0.0 {
                    Vec::new()
                } else {
                    vec![GestureAction::PointerDelta {
                        dx: dx_or_x,
                        dy: dy_or_y,
                    }]
                }
            }
            GestureMode::DirectTouch => vec![GestureAction::PointerMoveAbsolute {
                x_px: dx_or_x,
                y_px: dy_or_y,
            }],
        }
    }

    /// Promotes an active `LeftDrag` into `DragLocked` (`MobileGesture.tla` op 7).
    pub fn lock_drag(&mut self) -> Vec<GestureAction> {
        if self.state != GestureState::LeftDrag {
            return Vec::new();
        }
        self.state = GestureState::DragLocked;
        Vec::new()
    }

    /// Cleanly terminates `LeftDrag` or `DragLocked`, emitting a paired left-button `Up`
    /// (`MobileGesture.tla` op 8, `DragAlwaysPaired`).
    pub fn end_drag(&mut self) -> Vec<GestureAction> {
        if !matches!(
            self.state,
            GestureState::LeftDrag | GestureState::DragLocked
        ) {
            return Vec::new();
        }
        self.state = GestureState::Idle;
        self.drag_open = false;
        self.disambig = None;
        if self.left_down {
            self.left_down = false;
            vec![GestureAction::MouseButton {
                button: MouseButton::Left,
                down: false,
            }]
        } else {
            Vec::new()
        }
    }

    /// Enters three-finger monitor-switch / keyboard-toggle gesture (`MobileGesture.tla` op 9).
    ///
    /// Allowed in `view_only` because switching local viewed monitor or toggling local UI does
    /// not mutate remote input state.
    pub fn start_three_finger_switch(
        &mut self,
        direction: Option<MonitorSwitchDirection>,
    ) -> Vec<GestureAction> {
        if !matches!(
            self.state,
            GestureState::Idle | GestureState::PendingDisambig | GestureState::PointerMove
        ) {
            return Vec::new();
        }
        self.state = GestureState::ThreeFingerSwitch;
        self.disambig = None;
        match direction {
            Some(dir) => vec![GestureAction::SwitchMonitor { direction: dir }],
            None => Vec::new(),
        }
    }

    /// Classifies a three-finger horizontal swipe (`|dx_px| >= threshold`) to switch remote monitor.
    pub fn three_finger_swipe_monitor(&mut self, dx_px: f32) -> Vec<GestureAction> {
        if !dx_px.is_finite() || dx_px.abs() < self.config.three_finger_swipe_threshold_px {
            return Vec::new();
        }
        let direction = if dx_px > 0.0 {
            MonitorSwitchDirection::Next
        } else {
            MonitorSwitchDirection::Previous
        };
        if self.state == GestureState::ThreeFingerSwitch {
            vec![GestureAction::SwitchMonitor { direction }]
        } else {
            self.start_three_finger_switch(Some(direction))
        }
    }

    /// Classifies a three-finger tap to toggle the local soft keyboard.
    pub fn three_finger_tap_toggle_keyboard(&mut self) -> Vec<GestureAction> {
        if self.state == GestureState::ThreeFingerSwitch {
            self.state = GestureState::Idle;
            return vec![GestureAction::ToggleSoftKeyboard];
        }
        if matches!(
            self.state,
            GestureState::Idle | GestureState::PendingDisambig | GestureState::PointerMove
        ) {
            self.disambig = None;
            self.state = GestureState::Idle;
            return vec![GestureAction::ToggleSoftKeyboard];
        }
        Vec::new()
    }

    /// Completes a non-drag gesture on finger lift (`MobileGesture.tla` op 10).
    ///
    /// - If `RightClick` was active, atomically emits the paired right-button `Up`.
    /// - If in `LeftDrag` or `DragLocked`, does NOT silently drop `left_down` (drag lifecycle
    ///   must close via [`Self::end_drag`] or an interrupt, enforcing `DragAlwaysPaired`).
    pub fn gesture_lift(&mut self) -> Vec<GestureAction> {
        if !matches!(
            self.state,
            GestureState::PendingDisambig
                | GestureState::PointerMove
                | GestureState::TwoFingerScroll
                | GestureState::PinchZoom
                | GestureState::RightClick
                | GestureState::ThreeFingerSwitch
        ) {
            return Vec::new();
        }
        self.state = GestureState::Idle;
        self.disambig = None;
        if self.right_down {
            self.right_down = false;
            vec![GestureAction::MouseButton {
                button: MouseButton::Right,
                down: false,
            }]
        } else {
            Vec::new()
        }
    }

    /// Emits a complete paired click (`Down` + `Up`) from `Idle` or `PointerMove` when not `view_only`.
    pub fn tap_click(&mut self, button: MouseButton) -> Vec<GestureAction> {
        if self.view_only || !matches!(self.state, GestureState::Idle | GestureState::PointerMove) {
            return Vec::new();
        }
        self.state = GestureState::Idle;
        self.disambig = None;
        vec![
            GestureAction::MouseButton { button, down: true },
            GestureAction::MouseButton {
                button,
                down: false,
            },
        ]
    }

    /// Toggles a sticky modifier key (`MobileGesture.tla` op 11).
    ///
    /// Blocked in `view_only` mode (`ViewOnlyBlocksMutation`).
    pub fn toggle_sticky_modifier(&mut self, code: KeyCode) -> Vec<GestureAction> {
        if self.view_only {
            return Vec::new();
        }
        let Some((canonical, down)) = self.sticky_mods.toggle(code) else {
            return Vec::new();
        };
        vec![
            GestureAction::Key {
                code: canonical,
                down,
            },
            GestureAction::ModifierSync {
                mask: self.sticky_mods.bits(),
            },
        ]
    }

    /// Sets or clears `view_only` mode (`MobileGesture.tla` op 12).
    ///
    /// Entering `view_only = true`:
    /// - Preserves `PinchZoom` if currently zooming; resets any other gesture to `Idle`.
    /// - Atomically releases all held mouse buttons and sticky modifiers (`ViewOnlyBlocksMutation`
    ///   & `DragAlwaysPaired`).
    pub fn set_view_only(&mut self, view_only: bool) -> Vec<GestureAction> {
        if self.view_only == view_only {
            return Vec::new();
        }
        self.view_only = view_only;
        let mut actions = Vec::new();
        if view_only {
            if self.state != GestureState::PinchZoom {
                self.state = GestureState::Idle;
            }
            self.disambig = None;
            self.drag_open = false;
            self.release_held_inputs_into(&mut actions);
        }
        actions.push(GestureAction::ViewOnlyChanged { view_only });
        actions
    }

    /// Toggles `view_only` mode (`MobileGesture.tla` op 12 convenience wrapper).
    pub fn toggle_view_only(&mut self) -> Vec<GestureAction> {
        self.set_view_only(!self.view_only)
    }

    /// Handles an external interrupt (`MobileGesture.tla` ops `13..=17`).
    ///
    /// Atomically returns to `Idle`, clears `drag_open`, and emits paired `Up` actions for every
    /// held mouse button and latched sticky modifier (`ZeroStuckButtonsOnInterrupt`).
    pub fn interrupt(&mut self, interrupt: GestureInterrupt) -> Vec<GestureAction> {
        let mut actions = Vec::new();
        self.state = GestureState::Idle;
        self.disambig = None;
        self.drag_open = false;
        self.release_held_inputs_into(&mut actions);
        if interrupt == GestureInterrupt::SwitchMode {
            self.mode = self.mode.toggled();
            actions.push(GestureAction::ModeChanged { mode: self.mode });
        }
        actions.push(GestureAction::InterruptCleared { interrupt });
        actions
    }

    /// Switches explicitly to `mode`; if `mode` differs from current, triggers
    /// [`GestureInterrupt::SwitchMode`] so all held inputs are atomically released.
    pub fn set_mode(&mut self, mode: GestureMode) -> Vec<GestureAction> {
        if self.mode == mode {
            return Vec::new();
        }
        self.interrupt(GestureInterrupt::SwitchMode)
    }

    fn release_held_inputs_into(&mut self, actions: &mut Vec<GestureAction>) {
        if self.left_down {
            self.left_down = false;
            actions.push(GestureAction::MouseButton {
                button: MouseButton::Left,
                down: false,
            });
        }
        if self.right_down {
            self.right_down = false;
            actions.push(GestureAction::MouseButton {
                button: MouseButton::Right,
                down: false,
            });
        }
        if !self.sticky_mods.is_empty() {
            for code in self.sticky_mods.clear_all() {
                actions.push(GestureAction::Key { code, down: false });
            }
            actions.push(GestureAction::ModifierSync { mask: 0 });
        }
    }
}

#[inline]
fn midpoint(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    (f32::midpoint(a.0, b.0), f32::midpoint(a.1, b.1))
}

#[inline]
fn distance(a: (f32, f32), b: (f32, f32)) -> f32 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    (dx * dx + dy * dy).sqrt()
}
