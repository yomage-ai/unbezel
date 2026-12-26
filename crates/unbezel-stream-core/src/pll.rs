//! Receiver `VBlank` Phase-Locked Loop (`VsyncPll`).
//!
//! Tracks the phase error between receiver decode completion and receiver
//! display `VBlank` scanout, computing smooth, ppm-bounded sender capture-
//! interval adjustments so decoded frames finish right before scanout
//! (`< 0.8 ms` target margin) without judder or an extra full-frame `VSync` stall.

/// Configuration for [`VsyncPll`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VsyncPllConfig {
    /// Nominal receiver display refresh period in microseconds (e.g. `16_666.667` for 60 Hz).
    pub nominal_period_us: f64,
    /// Target pre-scanout margin in microseconds (default `500.0 us`, strictly `< 800 us`).
    pub target_margin_us: f64,
    /// Maximum allowed frequency slew in parts-per-million (`+/- max_ppm`, default `2000.0`).
    pub max_ppm: f64,
    /// Discrete-time loop natural frequency in radians/frame (default `0.12`).
    pub natural_freq_rad: f64,
    /// Damping ratio (`0.7..=1.0`, default `0.85` critically damped).
    pub damping_ratio: f64,
    /// Phase-error tolerance (microseconds) around `target_margin_us` to consider locked.
    pub lock_tolerance_us: f64,
    /// Consecutive frames inside `lock_tolerance_us` required to declare lock.
    pub lock_hold_frames: u32,
}

impl Default for VsyncPllConfig {
    fn default() -> Self {
        Self::for_refresh_hz(60.0)
    }
}

impl VsyncPllConfig {
    /// Builds a critically damped PLL config for a display running at `refresh_hz` (e.g. `60.0`, `120.0`, `144.0`).
    pub fn for_refresh_hz(refresh_hz: f64) -> Self {
        let hz = refresh_hz.clamp(24.0, 480.0);
        Self {
            nominal_period_us: 1_000_000.0 / hz,
            target_margin_us: 500.0,
            max_ppm: 2_000.0,
            natural_freq_rad: 0.12,
            damping_ratio: 0.85,
            lock_tolerance_us: 250.0,
            lock_hold_frames: 12,
        }
    }
}

/// Measurement passed into [`VsyncPll::update`] for each decoded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VsyncPllSample {
    /// Receiver timestamp (microseconds) when frame decode completed.
    pub decode_done_ts_us: u64,
    /// Receiver timestamp (microseconds) of the nearest/upcoming `VBlank` scanout.
    pub vblank_ts_us: u64,
}

/// Output snapshot from [`VsyncPll`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VsyncPllSnapshot {
    /// Wrapped pre-scanout margin in microseconds (`> 0` means decode finished before `VBlank`).
    pub measured_margin_us: f64,
    /// Filtered phase error (`measured_margin_us - target_margin_us`) in microseconds.
    pub phase_error_us: f64,
    /// Smooth ppm-bounded frequency adjustment (`[-max_ppm, +max_ppm]`).
    pub freq_offset_ppm: f64,
    /// Estimated persistent crystal clock skew (integrator state) in ppm.
    pub clock_drift_ppm: f64,
    /// Recommended sender capture interval in microseconds (`nominal_period * (1 + ppm * 1e-6)`).
    pub capture_interval_us: f64,
    /// `true` once phase has remained within `lock_tolerance_us` for `lock_hold_frames`.
    pub locked: bool,
}

/// Second-order critically damped digital PI Phase-Locked Loop with median-of-3
/// jitter spike rejection and anti-windup clamping. Zero heap allocations.
#[derive(Debug, Clone)]
pub struct VsyncPll {
    config: VsyncPllConfig,
    kp_ppm_per_us: f64,
    ki_ppm_per_us: f64,
    /// Median-of-3 ring buffer for rejecting single-frame network jitter spikes.
    err_history: [f64; 3],
    sample_count: u64,
    filtered_error_us: f64,
    measured_margin_us: f64,
    integrator_ppm: f64,
    freq_offset_ppm: f64,
    locked_streak: u32,
    locked: bool,
}

impl Default for VsyncPll {
    fn default() -> Self {
        Self::new(VsyncPllConfig::default())
    }
}

impl VsyncPll {
    /// Constructs a new `VSync` PLL with automatically scaled critically damped PI gains.
    pub fn new(config: VsyncPllConfig) -> Self {
        let period = config.nominal_period_us.max(1_000.0);
        let max_ppm = config.max_ppm.abs().max(10.0);
        let wn = config.natural_freq_rad.clamp(0.01, 0.5);
        let zeta = config.damping_ratio.clamp(0.5, 1.5);

        // Plant gain G = period_us * 1e-6 (microseconds of phase shift per ppm per frame).
        let plant_gain = period * 1e-6;
        let kp_ppm_per_us = (2.0 * zeta * wn) / plant_gain;
        let ki_ppm_per_us = (wn * wn) / plant_gain;

        Self {
            config: VsyncPllConfig {
                nominal_period_us: period,
                max_ppm,
                natural_freq_rad: wn,
                damping_ratio: zeta,
                ..config
            },
            kp_ppm_per_us,
            ki_ppm_per_us,
            err_history: [0.0; 3],
            sample_count: 0,
            filtered_error_us: 0.0,
            measured_margin_us: config.target_margin_us,
            integrator_ppm: 0.0,
            freq_offset_ppm: 0.0,
            locked_streak: 0,
            locked: false,
        }
    }

    /// Resets filter and lock state without changing configuration.
    pub fn reset(&mut self) {
        self.err_history = [0.0; 3];
        self.sample_count = 0;
        self.filtered_error_us = 0.0;
        self.measured_margin_us = self.config.target_margin_us;
        self.integrator_ppm = 0.0;
        self.freq_offset_ppm = 0.0;
        self.locked_streak = 0;
        self.locked = false;
    }

    /// Updates the PLL with a new `(decode_done_ts_us, vblank_ts_us)` observation
    /// and returns the updated capture-interval recommendation.
    #[inline]
    pub fn update(&mut self, sample: VsyncPllSample) -> VsyncPllSnapshot {
        let raw_diff = sample.vblank_ts_us as f64 - sample.decode_done_ts_us as f64;
        let margin_us = wrap_phase_us(raw_diff, self.config.nominal_period_us);
        self.update_margin_us(margin_us)
    }

    /// Updates the PLL directly from a signed pre-scanout margin in microseconds
    /// (`> 0` = finished before `VBlank`, `< 0` = missed `VBlank`).
    #[inline]
    pub fn update_margin_us(&mut self, margin_us: f64) -> VsyncPllSnapshot {
        let wrapped_margin = wrap_phase_us(margin_us, self.config.nominal_period_us);
        self.measured_margin_us = wrapped_margin;

        // Error in `[-period/2, +period/2]`: positive means frame arrived too early
        // (sender should slow down -> positive ppm); negative means too late (speed up).
        let raw_error = wrap_phase_us(
            wrapped_margin - self.config.target_margin_us,
            self.config.nominal_period_us,
        );

        let slot = (self.sample_count % 3) as usize;
        self.err_history[slot] = raw_error;
        self.sample_count += 1;

        // Median-of-3 spike rejection once 3 samples are populated.
        let filtered = if self.sample_count >= 3 {
            median3(
                self.err_history[0],
                self.err_history[1],
                self.err_history[2],
            )
        } else {
            raw_error
        };
        self.filtered_error_us = filtered;

        let p_term = self.kp_ppm_per_us * filtered;
        let max_ppm = self.config.max_ppm;
        let tentative_out = p_term + self.integrator_ppm;

        // Conditional anti-windup: only integrate when output is not saturated in the error's sign.
        let saturated_high = tentative_out >= max_ppm && filtered > 0.0;
        let saturated_low = tentative_out <= -max_ppm && filtered < 0.0;
        if !saturated_high && !saturated_low {
            self.integrator_ppm =
                (self.integrator_ppm + self.ki_ppm_per_us * filtered).clamp(-max_ppm, max_ppm);
        }

        self.freq_offset_ppm = (p_term + self.integrator_ppm).clamp(-max_ppm, max_ppm);

        if filtered.abs() <= self.config.lock_tolerance_us {
            self.locked_streak = self.locked_streak.saturating_add(1);
            if self.locked_streak >= self.config.lock_hold_frames {
                self.locked = true;
            }
        } else {
            self.locked_streak = 0;
            self.locked = false;
        }

        self.snapshot()
    }

    /// Returns the recommended sender capture interval in microseconds.
    #[inline]
    pub fn capture_interval_us(&self) -> f64 {
        self.config.nominal_period_us * (1.0 + self.freq_offset_ppm * 1e-6)
    }

    /// Returns the current smooth ppm frequency adjustment (`[-max_ppm, +max_ppm]`).
    #[inline]
    pub const fn freq_offset_ppm(&self) -> f64 {
        self.freq_offset_ppm
    }

    /// Returns `true` when decode arrival phase is locked near `target_margin_us`.
    #[inline]
    pub const fn is_locked(&self) -> bool {
        self.locked
    }

    /// Returns a full read-only snapshot of the PLL state.
    #[inline]
    pub fn snapshot(&self) -> VsyncPllSnapshot {
        VsyncPllSnapshot {
            measured_margin_us: self.measured_margin_us,
            phase_error_us: self.filtered_error_us,
            freq_offset_ppm: self.freq_offset_ppm,
            clock_drift_ppm: self.integrator_ppm,
            capture_interval_us: self.capture_interval_us(),
            locked: self.locked,
        }
    }
}

/// Wraps a time difference into `[-period / 2, +period / 2)`.
#[inline]
fn wrap_phase_us(delta_us: f64, period_us: f64) -> f64 {
    let mut r = delta_us % period_us;
    let half = 0.5 * period_us;
    if r >= half {
        r -= period_us;
    } else if r < -half {
        r += period_us;
    }
    r
}

/// Branchless-friendly median of three `f64` values.
#[inline]
fn median3(a: f64, b: f64, c: f64) -> f64 {
    a.max(b).min(a.min(b).max(c))
}
