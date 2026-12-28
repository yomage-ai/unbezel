use unbezel_proto::{Edge, KeyCode};

/// Minimum dwell time (ms) applied when pushing into or out of a `SlideScreen` peer,
/// preventing incidental scrollbar hits from triggering a full-screen slide transition.
pub const SLIDE_SCREEN_MIN_DWELL_MS: u64 = 110;
/// Minimum deliberate push-through distance (mm) applied for `SlideScreen` edge crossings.
pub const SLIDE_SCREEN_MIN_PUSH_THROUGH_MM: f32 = 28.0;

/// Configuration controlling screen-edge resistance to avoid accidental crossing
/// (e.g., Windows Aero Snap, fullscreen games, video timeline scrubbing).
#[derive(Debug, Clone, PartialEq)]
pub struct EdgeResistanceConfig {
    /// Minimum continuous dwell time against the edge before crossing (ms).
    pub dwell_ms: u64,
    /// Deliberate push distance (in millimeters) that immediately breaks through the edge.
    pub push_through_mm: f32,
    /// Cooldown after a crossing so small hand jitter does not bounce back across the seam.
    pub reentry_cooldown_ms: u64,
    /// Prevent crossing while the active screen is running a fullscreen application.
    pub lock_on_fullscreen: bool,
    /// Holding this modifier bypasses dwell resistance and fullscreen edge lock.
    pub bypass_modifier: Option<KeyCode>,
}

impl Default for EdgeResistanceConfig {
    fn default() -> Self {
        Self {
            dwell_ms: 120,
            push_through_mm: 18.0,
            reentry_cooldown_ms: 180,
            lock_on_fullscreen: true,
            bypass_modifier: Some(KeyCode::AltLeft),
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
}

impl EdgeResistanceTracker {
    pub fn new(config: EdgeResistanceConfig) -> Self {
        Self {
            config,
            pushing: None,
            last_cross_at_ms: None,
        }
    }

    pub fn config(&self) -> &EdgeResistanceConfig {
        &self.config
    }

    pub fn set_dwell_ms(&mut self, dwell_ms: u64) {
        self.config.dwell_ms = dwell_ms;
        self.pushing = None;
    }

    pub fn reset_push(&mut self) {
        self.pushing = None;
    }

    /// Returns `(edge, started_at_ms)` if an edge push is currently holding in dwell resistance.
    pub fn pending_push(&self) -> Option<(Edge, u64)> {
        self.pushing.map(|p| (p.edge, p.started_at_ms))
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
            push_mm,
            now_ms,
            fullscreen_active,
            bypass_held,
            self.config.dwell_ms,
            self.config.push_through_mm,
        )
    }

    /// Evaluates edge resistance using the firmer `SlideScreen` profile (at least
    /// [`SLIDE_SCREEN_MIN_DWELL_MS`] dwell and [`SLIDE_SCREEN_MIN_PUSH_THROUGH_MM`] push-through)
    /// and returns `(decision, approach_progress)` where `approach_progress` is in `0.0..=1.0`.
    pub fn evaluate_slide(
        &mut self,
        edge: Edge,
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
            push_mm,
            now_ms,
            fullscreen_active,
            bypass_held,
            dwell_ms,
            push_through_mm,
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
                    accumulated_mm / push_through_mm
                } else {
                    0.0
                };
                time_p.max(push_p).clamp(0.0, 1.0)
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
        push_mm: f32,
        now_ms: u64,
        fullscreen_active: bool,
        bypass_held: bool,
        dwell_ms: u64,
        push_through_mm: f32,
    ) -> EdgeDecision {
        if let Some(last) = self.last_cross_at_ms
            && now_ms.saturating_sub(last) < self.config.reentry_cooldown_ms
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
        if elapsed_ms >= dwell_ms || state.accumulated_mm >= push_through_mm {
            self.pushing = None;
            self.last_cross_at_ms = Some(now_ms);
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
        // Immediate bounce back at t=1150ms is blocked by reentry cooldown.
        assert_eq!(
            tracker.evaluate(Edge::Left, 5.0, 1150, false, false),
            EdgeDecision::Cooldown
        );
        // Deliberate fast push after cooldown (>18mm) breaks through immediately.
        assert_eq!(
            tracker.evaluate(Edge::Left, 22.0, 1400, false, false),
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
    fn slide_profile_enforces_firmer_dwell_even_when_physical_dwell_is_zero() {
        let cfg = EdgeResistanceConfig {
            dwell_ms: 0,
            ..EdgeResistanceConfig::default()
        };
        let mut tracker = EdgeResistanceTracker::new(cfg);

        // Even with global 0ms dwell, slide mode holds on gentle edge touch and reports progress.
        let (dec, p1) = tracker.evaluate_slide(Edge::Right, 3.0, 1000, false, false);
        assert!(matches!(dec, EdgeDecision::Holding { elapsed_ms: 0, .. }));
        assert!(p1 > 0.0 && p1 < 0.25, "p1={p1}");

        // Continued push reaches >= 0.25 pre-warm threshold while still holding.
        let (dec, p2) = tracker.evaluate_slide(Edge::Right, 5.0, 1040, false, false);
        assert!(matches!(dec, EdgeDecision::Holding { elapsed_ms: 40, .. }));
        assert!((0.25..1.0).contains(&p2), "p2={p2}");

        // Reaching SLIDE_SCREEN_MIN_DWELL_MS (110ms) breaks through cleanly.
        let (dec, p3) = tracker.evaluate_slide(Edge::Right, 1.0, 1110, false, false);
        assert_eq!(dec, EdgeDecision::Cross);
        assert!((p3 - 1.0).abs() < f32::EPSILON);
    }
}
