use unbezel_proto::{Edge, KeyCode};

/// Minimum dwell time (ms) applied when pushing into or out of a `SlideScreen` peer,
/// preventing incidental scrollbar hits from triggering a full-screen slide transition.
pub const SLIDE_SCREEN_MIN_DWELL_MS: u64 = 200;
/// Minimum deliberate push-through distance (mm) applied for `SlideScreen` edge crossings.
pub const SLIDE_SCREEN_MIN_PUSH_THROUGH_MM: f32 = 55.0;
/// Minimum sustained push duration (ms) required before `SLIDE_SCREEN_MIN_PUSH_THROUGH_MM`
/// can break through early, preventing fast 20–40 ms wrist flicks from accidentally sliding in.
pub const SLIDE_SCREEN_MIN_PUSH_DURATION_MS: u64 = 80;
/// Asymmetric cooldown (ms) on the opposite/reverse edge right after crossing a seam,
/// preventing unconscious reverse nudges while adapting to the newly entered screen.
pub const DEFAULT_REVERSE_REENTRY_COOLDOWN_MS: u64 = 550;

/// Configuration controlling screen-edge resistance to avoid accidental crossing
/// (e.g., Windows Aero Snap, fullscreen games, video timeline scrubbing).
#[derive(Debug, Clone, PartialEq)]
pub struct EdgeResistanceConfig {
    /// Minimum continuous dwell time against the edge before crossing (ms).
    pub dwell_ms: u64,
    /// Deliberate push distance (in millimeters) that immediately breaks through the edge.
    pub push_through_mm: f32,
    /// Cooldown after a crossing so small hand jitter does not bounce across any seam.
    pub reentry_cooldown_ms: u64,
    /// Longer cooldown specifically on the reverse edge (`last_cross_edge.opposite()`) right
    /// after entering a screen so brief disorientation never bounces back immediately.
    pub reverse_reentry_cooldown_ms: u64,
    /// Prevent crossing while the active screen is running a fullscreen application.
    pub lock_on_fullscreen: bool,
    /// Holding this modifier bypasses dwell resistance and fullscreen edge lock.
    pub bypass_modifier: Option<KeyCode>,
    /// Optional modifier key that temporarily resolves a `Physical` peer edge push as
    /// `CrossingMode::SlideScreen` in `Desk` mode without mutating saved peer settings.
    pub slide_override_modifier: Option<KeyCode>,
}

impl Default for EdgeResistanceConfig {
    fn default() -> Self {
        Self {
            dwell_ms: 120,
            push_through_mm: 18.0,
            reentry_cooldown_ms: 200,
            reverse_reentry_cooldown_ms: DEFAULT_REVERSE_REENTRY_COOLDOWN_MS,
            lock_on_fullscreen: true,
            bypass_modifier: Some(KeyCode::AltLeft),
            slide_override_modifier: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EdgeDecision {
    Cooldown,
    LockedByFullscreen,
    Holding { elapsed_ms: u64, accumulated_mm: f32 },
    Cross,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct EdgePushState {
    edge: Edge,
    started_at_ms: u64,
    accumulated_mm: f32,
}

/// Stateful edge-resistance evaluator with deterministic clock input.
#[derive(Debug, Clone)]
pub struct EdgeResistanceTracker {
    config: EdgeResistanceConfig,
    pushing: Option<EdgePushState>,
    last_cross_at_ms: Option<u64>,
    /// Edge that receives [`EdgeResistanceConfig::reverse_reentry_cooldown_ms`] after the last
    /// crossing (normally `cross_edge.opposite()`, or `cross_edge` itself after an
    /// occupied-return-edge same-edge toggle-back).
    long_cooldown_edge: Option<Edge>,
    /// Optional local physical monitor scope for [`Self::long_cooldown_edge`]. `None` applies
    /// globally (e.g. physical remote crossings); `Some(m)` restricts the extended 550 ms
    /// cooldown to monitor `m` so sibling local monitors are never stalled by another monitor's
    /// slide transition.
    long_cooldown_monitor: Option<usize>,
}

impl EdgeResistanceTracker {
    pub fn new(config: EdgeResistanceConfig) -> Self {
        Self {
            config,
            pushing: None,
            last_cross_at_ms: None,
            long_cooldown_edge: None,
            long_cooldown_monitor: None,
        }
    }

    pub fn config(&self) -> &EdgeResistanceConfig {
        &self.config
    }

    pub fn set_dwell_ms(&mut self, dwell_ms: u64) {
        self.config.dwell_ms = dwell_ms;
        self.pushing = None;
    }

    pub fn set_slide_override_modifier(&mut self, modifier: Option<KeyCode>) {
        self.config.slide_override_modifier = modifier;
    }

    pub fn reset_push(&mut self) {
        self.pushing = None;
    }

    /// Returns `(edge, started_at_ms)` if an edge push is currently holding in dwell resistance.
    pub fn pending_push(&self) -> Option<(Edge, u64)> {
        self.pushing.map(|p| (p.edge, p.started_at_ms))
    }

    /// Returns `(edge, started_at_ms, accumulated_mm)` if an edge push is currently holding.
    pub fn pending_push_state(&self) -> Option<(Edge, u64, f32)> {
        self.pushing
            .map(|p| (p.edge, p.started_at_ms, p.accumulated_mm))
    }

    /// Returns the effective dwell threshold in milliseconds for `is_slide` vs physical crossing.
    pub fn effective_dwell_ms(&self, is_slide: bool) -> u64 {
        if is_slide {
            self.config.dwell_ms.max(SLIDE_SCREEN_MIN_DWELL_MS)
        } else {
            self.config.dwell_ms
        }
    }

    pub fn record_manual_cross(&mut self, now_ms: u64) {
        self.pushing = None;
        self.last_cross_at_ms = Some(now_ms);
        self.long_cooldown_edge = None;
        self.long_cooldown_monitor = None;
    }

    /// Records a directional crossing along `edge` so immediate reverse pushes along
    /// `edge.opposite()` receive [`EdgeResistanceConfig::reverse_reentry_cooldown_ms`].
    pub fn record_manual_cross_edge(&mut self, edge: Edge, now_ms: u64) {
        self.pushing = None;
        self.last_cross_at_ms = Some(now_ms);
        self.long_cooldown_edge = Some(edge.opposite());
        self.long_cooldown_monitor = None;
    }

    /// Monitor-scoped variant of [`Self::record_manual_cross_edge`] for local slide transitions.
    pub fn record_manual_cross_edge_on(
        &mut self,
        monitor_index: usize,
        edge: Edge,
        now_ms: u64,
    ) {
        self.pushing = None;
        self.last_cross_at_ms = Some(now_ms);
        self.long_cooldown_edge = Some(edge.opposite());
        self.long_cooldown_monitor = Some(monitor_index);
    }

    /// Records a same-edge toggle-back exit along `edge` so continuing to push `edge` receives
    /// [`EdgeResistanceConfig::reverse_reentry_cooldown_ms`] (550 ms default), preventing
    /// immediate bounce re-entry into the just-dismissed slide viewport.
    pub fn record_manual_cross_same_edge(&mut self, edge: Edge, now_ms: u64) {
        self.pushing = None;
        self.last_cross_at_ms = Some(now_ms);
        self.long_cooldown_edge = Some(edge);
        self.long_cooldown_monitor = None;
    }

    /// Monitor-scoped variant of [`Self::record_manual_cross_same_edge`] so a toggle-back on
    /// `monitor_index` blocks bounce re-entry on `monitor_index` without stalling sibling monitors.
    pub fn record_manual_cross_same_edge_on(
        &mut self,
        monitor_index: usize,
        edge: Edge,
        now_ms: u64,
    ) {
        self.pushing = None;
        self.last_cross_at_ms = Some(now_ms);
        self.long_cooldown_edge = Some(edge);
        self.long_cooldown_monitor = Some(monitor_index);
    }

    pub fn evaluate(
        &mut self,
        edge: Edge,
        push_mm: f32,
        now_ms: u64,
        fullscreen_active: bool,
        bypass_held: bool,
    ) -> EdgeDecision {
        self.evaluate_with_thresholds(
            edge,
            None,
            None,
            push_mm,
            now_ms,
            fullscreen_active,
            bypass_held,
            self.config.dwell_ms,
            self.config.push_through_mm,
            0,
        )
    }

    /// Evaluates edge resistance using the firmer `SlideScreen` profile (at least
    /// [`SLIDE_SCREEN_MIN_DWELL_MS`] dwell, [`SLIDE_SCREEN_MIN_PUSH_THROUGH_MM`] push-through,
    /// and [`SLIDE_SCREEN_MIN_PUSH_DURATION_MS`] sustained push guard) and returns
    /// `(decision, approach_progress)` where `approach_progress` is in `0.0..=1.0`.
    pub fn evaluate_slide(
        &mut self,
        edge: Edge,
        push_mm: f32,
        now_ms: u64,
        fullscreen_active: bool,
        bypass_held: bool,
    ) -> (EdgeDecision, f32) {
        self.evaluate_slide_inner(edge, None, push_mm, now_ms, fullscreen_active, bypass_held)
    }

    /// Monitor-scoped variant of [`Self::evaluate_slide`] that scopes extended reverse/same-edge
    /// cooldowns to `monitor_index` so sibling monitors stay independently crossable.
    pub fn evaluate_slide_on(
        &mut self,
        monitor_index: usize,
        edge: Edge,
        push_mm: f32,
        now_ms: u64,
        fullscreen_active: bool,
        bypass_held: bool,
    ) -> (EdgeDecision, f32) {
        self.evaluate_slide_inner(
            edge,
            Some(monitor_index),
            push_mm,
            now_ms,
            fullscreen_active,
            bypass_held,
        )
    }

    fn evaluate_slide_inner(
        &mut self,
        edge: Edge,
        monitor_scope: Option<usize>,
        push_mm: f32,
        now_ms: u64,
        fullscreen_active: bool,
        bypass_held: bool,
    ) -> (EdgeDecision, f32) {
        let dwell_ms = self.config.dwell_ms.max(SLIDE_SCREEN_MIN_DWELL_MS);
        let push_through_mm = self
            .config
            .push_through_mm
            .max(SLIDE_SCREEN_MIN_PUSH_THROUGH_MM);
        let decision = self.evaluate_with_thresholds(
            edge,
            monitor_scope,
            monitor_scope,
            push_mm,
            now_ms,
            fullscreen_active,
            bypass_held,
            dwell_ms,
            push_through_mm,
            SLIDE_SCREEN_MIN_PUSH_DURATION_MS,
        );
        let progress = match decision {
            EdgeDecision::Holding {
                elapsed_ms,
                accumulated_mm,
            } => {
                let time_p = if dwell_ms > 0 {
                    (elapsed_ms as f32) / (dwell_ms as f32)
                } else {
                    0.0
                };
                let push_p = if push_through_mm > 0.0 {
                    let raw = accumulated_mm / push_through_mm;
                    if elapsed_ms < SLIDE_SCREEN_MIN_PUSH_DURATION_MS {
                        raw.min(0.95)
                    } else {
                        raw
                    }
                } else {
                    0.0
                };
                time_p.max(push_p).clamp(0.0, 0.99)
            }
            EdgeDecision::Cross => 1.0,
            EdgeDecision::Cooldown | EdgeDecision::LockedByFullscreen => 0.0,
        };
        (decision, progress)
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_with_thresholds(
        &mut self,
        edge: Edge,
        check_monitor: Option<usize>,
        record_monitor: Option<usize>,
        push_mm: f32,
        now_ms: u64,
        fullscreen_active: bool,
        bypass_held: bool,
        dwell_ms: u64,
        push_through_mm: f32,
        min_push_duration_ms: u64,
    ) -> EdgeDecision {
        let monitor_matches = match (self.long_cooldown_monitor, check_monitor) {
            (Some(recorded), Some(current)) => recorded == current,
            _ => true,
        };
        let effective_cooldown = if self.long_cooldown_edge == Some(edge) && monitor_matches {
            self.config
                .reentry_cooldown_ms
                .max(self.config.reverse_reentry_cooldown_ms)
        } else {
            self.config.reentry_cooldown_ms
        };
        if let Some(last) = self.last_cross_at_ms
            && now_ms.saturating_sub(last) < effective_cooldown
            && !bypass_held
        {
            self.pushing = None;
            return EdgeDecision::Cooldown;
        }

        if fullscreen_active && self.config.lock_on_fullscreen && !bypass_held {
            self.pushing = None;
            return EdgeDecision::LockedByFullscreen;
        }

        if bypass_held || dwell_ms == 0 {
            self.pushing = None;
            self.last_cross_at_ms = Some(now_ms);
            self.long_cooldown_edge = Some(edge.opposite());
            self.long_cooldown_monitor = record_monitor;
            return EdgeDecision::Cross;
        }

        let delta_mm = push_mm.max(0.0);
        let state = match self.pushing {
            Some(mut current) if current.edge == edge => {
                current.accumulated_mm += delta_mm;
                current
            }
            _ => EdgePushState {
                edge,
                started_at_ms: now_ms,
                accumulated_mm: delta_mm,
            },
        };

        let elapsed_ms = now_ms.saturating_sub(state.started_at_ms);
        let push_breakthrough =
            state.accumulated_mm >= push_through_mm && elapsed_ms >= min_push_duration_ms;
        if elapsed_ms >= dwell_ms || push_breakthrough {
            self.pushing = None;
            self.last_cross_at_ms = Some(now_ms);
            self.long_cooldown_edge = Some(edge.opposite());
            self.long_cooldown_monitor = record_monitor;
            EdgeDecision::Cross
        } else {
            self.pushing = Some(state);
            EdgeDecision::Holding {
                elapsed_ms,
                accumulated_mm: state.accumulated_mm,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dwell_and_push_through_and_cooldown_work() {
        let mut tracker = EdgeResistanceTracker::new(EdgeResistanceConfig::default());

        // First touch at t=1000ms holds (prevents Aero Snap accidental crossing).
        assert!(matches!(
            tracker.evaluate(Edge::Right, 2.0, 1000, false, false),
            EdgeDecision::Holding { elapsed_ms: 0, .. }
        ));
        // Still holding at t=1080ms.
        assert!(matches!(
            tracker.evaluate(Edge::Right, 2.0, 1080, false, false),
            EdgeDecision::Holding { elapsed_ms: 80, .. }
        ));
        // Crosses at t=1120ms (dwell == 120ms).
        assert_eq!(
            tracker.evaluate(Edge::Right, 1.0, 1120, false, false),
            EdgeDecision::Cross
        );
        // Immediate bounce back on the reverse edge at t=1150ms and t=1500ms is blocked by
        // asymmetric reverse-edge cooldown (550ms).
        assert_eq!(
            tracker.evaluate(Edge::Left, 5.0, 1150, false, false),
            EdgeDecision::Cooldown
        );
        assert_eq!(
            tracker.evaluate(Edge::Left, 25.0, 1500, false, false),
            EdgeDecision::Cooldown
        );
        // Continuing forward on the same (non-reverse) edge only waits the shorter general cooldown (200ms).
        assert_eq!(
            tracker.evaluate(Edge::Right, 22.0, 1340, false, false),
            EdgeDecision::Cross
        );
        // Deliberate fast push on reverse edge after reverse cooldown (>550ms) breaks through immediately.
        assert_eq!(
            tracker.evaluate(Edge::Left, 22.0, 1950, false, false),
            EdgeDecision::Cross
        );
    }

    #[test]
    fn fullscreen_locks_edge_unless_bypass_modifier_held() {
        let mut tracker = EdgeResistanceTracker::new(EdgeResistanceConfig::default());
        assert_eq!(
            tracker.evaluate(Edge::Right, 30.0, 2000, true, false),
            EdgeDecision::LockedByFullscreen
        );
        assert_eq!(
            tracker.evaluate(Edge::Right, 1.0, 2010, true, true),
            EdgeDecision::Cross
        );
    }

    #[test]
    fn slide_profile_enforces_firmer_dwell_and_rejects_fast_flicks() {
        let cfg = EdgeResistanceConfig {
            dwell_ms: 0,
            ..EdgeResistanceConfig::default()
        };
        let mut tracker = EdgeResistanceTracker::new(cfg);

        // Even with global 0ms dwell and a massive 70mm 20ms wrist flick, slide mode holds
        // until sustained duration reaches SLIDE_SCREEN_MIN_PUSH_DURATION_MS (80ms).
        let (dec, p1) = tracker.evaluate_slide(Edge::Right, 10.0, 1000, false, false);
        assert!(matches!(dec, EdgeDecision::Holding { elapsed_ms: 0, .. }));
        assert!(p1 > 0.0 && p1 < 0.25, "p1={p1}");

        let (dec, p_flick) = tracker.evaluate_slide(Edge::Right, 60.0, 1030, false, false);
        assert!(matches!(dec, EdgeDecision::Holding { elapsed_ms: 30, .. }));
        assert!((0.25..1.0).contains(&p_flick), "p_flick={p_flick}");

        // Holding a deliberate heavy push past SLIDE_SCREEN_MIN_PUSH_DURATION_MS (80ms) crosses.
        let (dec, p_break) = tracker.evaluate_slide(Edge::Right, 5.0, 1085, false, false);
        assert_eq!(dec, EdgeDecision::Cross);
        assert!((p_break - 1.0).abs() < f32::EPSILON);

        // Gentle stationary push (under 55mm) still requires full SLIDE_SCREEN_MIN_DWELL_MS (200ms).
        let mut gentle = EdgeResistanceTracker::new(EdgeResistanceConfig {
            dwell_ms: 0,
            ..EdgeResistanceConfig::default()
        });
        let (d0, _) = gentle.evaluate_slide(Edge::Right, 3.0, 2000, false, false);
        assert!(matches!(d0, EdgeDecision::Holding { .. }));
        let (d1, _) = gentle.evaluate_slide(Edge::Right, 3.0, 2150, false, false);
        assert!(matches!(d1, EdgeDecision::Holding { elapsed_ms: 150, .. }));
        let (d2, p2) = gentle.evaluate_slide(Edge::Right, 1.0, 2200, false, false);
        assert_eq!(d2, EdgeDecision::Cross);
        assert!((p2 - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn same_edge_toggle_back_cooldown_blocks_immediate_reentry_on_same_edge() {
        let mut tracker = EdgeResistanceTracker::new(EdgeResistanceConfig::default());
        tracker.record_manual_cross_same_edge(Edge::Right, 1_000);

        // Continuing to push Edge::Right within 550ms stays in Cooldown (even past 200ms).
        assert_eq!(
            tracker.evaluate_slide(Edge::Right, 80.0, 1_100, false, false).0,
            EdgeDecision::Cooldown
        );
        assert_eq!(
            tracker.evaluate_slide(Edge::Right, 80.0, 1_450, false, false).0,
            EdgeDecision::Cooldown
        );

        // Pushing a different edge (e.g. Left on another monitor) only waits the normal 200ms cooldown.
        assert!(matches!(
            tracker.evaluate_slide(Edge::Left, 4.0, 1_250, false, false).0,
            EdgeDecision::Holding { .. }
        ));

        // Reset and test Edge::Right past 550ms: allowed to begin dwell cleanly!
        let mut tracker2 = EdgeResistanceTracker::new(EdgeResistanceConfig::default());
        tracker2.record_manual_cross_same_edge(Edge::Right, 1_000);
        assert!(matches!(
            tracker2.evaluate_slide(Edge::Right, 4.0, 1_550, false, false).0,
            EdgeDecision::Holding { .. }
        ));
    }
}
