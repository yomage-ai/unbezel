//! Local drag gestures. Only the final invocation point leaves the input loop.
use unbezel_proto::{MODIFIER_SHIFT_LEFT, MODIFIER_SHIFT_RIGHT};

const SHAKE_MS: u64 = 650;
const STROKE: f32 = 24.0;

#[derive(Debug, Default)]
struct Axis {
    extreme: f32,
    direction: f32,
    // The previous two substantial reversals. Minor jitter never advances them.
    reversals: [Option<u64>; 2],
}

impl Axis {
    fn sample(&mut self, value: f32, now_ms: u64) -> bool {
        let delta = value - self.extreme;
        if self.direction * delta > 0.0 {
            self.extreme = value;
        } else if delta.abs() >= STROKE {
            self.extreme = value;
            let reversed = self.direction != 0.0;
            self.direction = delta.signum();
            if reversed {
                let first = self.reversals[0];
                self.reversals = [self.reversals[1], Some(now_ms)];
                return first.is_some_and(|at| now_ms.saturating_sub(at) <= SHAKE_MS);
            }
        }
        false
    }
}

#[derive(Debug, Default)]
pub(super) struct DrawerGesture {
    axes: [Axis; 2],
    pub(super) pointer: Option<(f32, f32)>,
    last_ms: u64,
    pub(super) invoked: bool,
    pub(super) cancelled: bool,
}

impl DrawerGesture {
    pub(super) fn sample(&mut self, point: (f32, f32), scale: f32, now_ms: u64) -> bool {
        let reset = self.pointer.is_none() || now_ms.saturating_sub(self.last_ms) > SHAKE_MS;
        self.pointer = Some(point);
        self.last_ms = now_ms;
        let mut shook = false;
        for (axis, value) in self.axes.iter_mut().zip([point.0 / scale, point.1 / scale]) {
            if reset {
                *axis = Axis {
                    extreme: value,
                    ..Axis::default()
                };
            } else {
                shook |= axis.sample(value, now_ms);
            }
        }
        shook
    }

    pub(super) fn shift_only(mask: u8) -> bool {
        let shift = MODIFIER_SHIFT_LEFT | MODIFIER_SHIFT_RIGHT;
        mask & shift != 0 && mask & !shift == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::MODIFIER_ALT_LEFT;

    #[test]
    fn shake_recognizes_either_axis_and_ignores_jitter_and_slow_drags() {
        for vertical in [true, false] {
            let mut drag = DrawerGesture::default();
            for (i, v) in [0.0, 40.0, -35.0, 30.0, -28.0].into_iter().enumerate() {
                let point = if vertical { (50.0, v) } else { (v, 50.0) };
                assert_eq!(drag.sample(point, 1.0, i as u64 * 90), i == 4);
            }
        }
        for (step, amplitude) in [(450, 60.0), (60, 8.0)] {
            let mut drag = DrawerGesture::default();
            for i in 0..20 {
                let x = if i % 2 == 0 { amplitude } else { -amplitude };
                assert!(!drag.sample((x, i as f32 * 30.0), 1.0, i * step));
            }
        }
    }

    #[test]
    fn shift_does_not_conflict_with_drawer_toggle_shortcut() {
        assert!(DrawerGesture::shift_only(MODIFIER_SHIFT_LEFT));
        assert!(DrawerGesture::shift_only(MODIFIER_SHIFT_RIGHT));
        assert!(!DrawerGesture::shift_only(
            MODIFIER_SHIFT_LEFT | MODIFIER_ALT_LEFT
        ));
        assert!(!DrawerGesture::shift_only(0));
    }
}
