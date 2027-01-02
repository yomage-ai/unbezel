//! USP-CC: Delay-Gradient Zero-Queue Congestion Control, Gilbert-Elliott
//! 2-State Burst/Random Loss Adaptive FEC, and Microsecond [`SlicePacer`].
//!
//! All data structures use fixed-size inline arrays so every steady-state
//! method performs **zero heap allocations** and runs in O(1) nanoseconds per packet.

use crate::{FLAG_END_OF_FRAME, PacketMeta, fec::MAX_PARITY_M, seq_diff};

/// Link queueing profile controlling the zero-queue target delay threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkProfile {
    /// Auto-detects LAN vs Wi-Fi from observed non-congested jitter floor.
    #[default]
    Auto,
    /// Wired Ethernet / Thunderbolt LAN: keeps queueing strictly `< 0.5 ms` (`400 us` target).
    Lan,
    /// Wireless Wi-Fi / 5GHz / 6GHz: keeps queueing strictly `< 3.0 ms` (`1800 us` trigger).
    Wifi,
    /// Public WAN / encrypted UDP relay (50–600+ ms RTT with 10–40 ms jitter and reordering):
    /// uses a `30 ms` queueing budget and RTT-paced cut cooldown so normal WAN jitter never
    /// collapses bitrate to floor.
    WanRelay,
}

/// Congestion detector state driven by the Kalman + OLS trendline OWD estimator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BandwidthState {
    /// Queuing delay is near zero and flat/falling; safe to probe bitrate smoothly upward.
    Underusing,
    /// Queuing delay is stable near target; hold bitrate steady.
    #[default]
    Normal,
    /// Queuing delay is growing or above budget; cut bitrate immediately to drain queue.
    Overusing,
}

/// Configuration for the Gilbert-Elliott 2-state burst/random loss tracker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GilbertElliottConfig {
    /// Reordering tolerance window in packets before declaring a missing seq lost (`0..=96`).
    pub reorder_window: u8,
    /// EWMA smoothing factor for transition probabilities (`0.01..=0.5`).
    pub ewma_alpha: f64,
    /// Tail-bound sigma multiplier (`z`) for binomial FEC coverage (default `4.5`).
    pub fec_sigma_z: f64,
    /// Maximum allowed parity overhead ratio relative to `data_k` (e.g. `1.0` allows up to `M = K`).
    pub max_overhead_ratio: f64,
    /// Hard cap on recommended `parity_m` (`<= 64`).
    pub max_parity_m: u8,
    /// Number of consecutive clean packets before decaying burst memory and dropping parity to `0`.
    pub clean_hold_packets: u32,
}

impl Default for GilbertElliottConfig {
    fn default() -> Self {
        Self {
            reorder_window: 32,
            ewma_alpha: 0.08,
            fec_sigma_z: 4.5,
            max_overhead_ratio: 1.0,
            max_parity_m: MAX_PARITY_M as u8,
            clean_hold_packets: 256,
        }
    }
}

/// Dynamic FEC geometry output from [`GilbertElliottTracker`] / [`UspCc`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FecRecommendation {
    /// Source symbols `K`.
    pub data_k: u8,
    /// Recommended Cauchy RS parity symbols `M` (`0` when clean).
    pub parity_m: u8,
    /// Estimated effective packet loss rate (`0.0..=1.0`).
    pub estimated_loss_rate: f64,
    /// Estimated mean consecutive loss burst length in packets (`>= 1.0`).
    pub estimated_mean_burst: f64,
}

/// Online 2-state Gilbert-Elliott burst/random loss tracker and adaptive FEC advisor.
///
/// Uses a 128-bit sliding reception bitmap to absorb benign packet reordering
/// without false loss inflation, and a 256-packet circular loss window for
/// instant parity ramp-up on loss onset. Zero heap allocations.
#[derive(Debug, Clone)]
pub struct GilbertElliottTracker {
    config: GilbertElliottConfig,
    initialized: bool,
    highest_seq: u16,
    /// Bit `d` is 1 iff sequence `highest_seq - d` has been received (`d in 0..128`).
    rx_bitmap: u128,
    /// Total sequence positions observed so far (caps saturation for initial ramp).
    seq_advance_count: u64,

    // 2-state Markov chain online parameter estimates:
    in_bad_state: bool,
    /// `P(G -> B)`: probability of entering burst/loss state from good state.
    p_g2b: f64,
    /// `P(B -> G)`: probability of leaving burst/loss state (`1 / mean_burst_len`).
    p_b2g: f64,
    /// Fast-reacting EWMA packet loss rate.
    ewma_loss: f64,
    /// EWMA of observed consecutive loss burst lengths.
    ewma_burst_len: f64,
    /// Current ongoing consecutive loss run length.
    current_burst_len: u32,
    /// Peak burst length observed in the current lossy episode.
    recent_max_burst: u32,
    /// Consecutive clean (delivered) packets since the most recent loss.
    clean_streak: u32,

    // Exact 256-packet sliding loss window (zero alloc).
    loss_ring: [u64; 4],
    ring_cursor: usize,
    ring_filled: u32,
    ring_losses: u32,

    // Lifetime totals.
    total_delivered: u64,
    total_lost: u64,
}

impl Default for GilbertElliottTracker {
    fn default() -> Self {
        Self::new(GilbertElliottConfig::default())
    }
}

impl GilbertElliottTracker {
    /// Creates a new tracker assuming an initially clean channel.
    pub fn new(config: GilbertElliottConfig) -> Self {
        Self {
            config: GilbertElliottConfig {
                reorder_window: config.reorder_window.min(96),
                max_parity_m: config.max_parity_m.min(MAX_PARITY_M as u8),
                ..config
            },
            initialized: false,
            highest_seq: 0,
            rx_bitmap: 0,
            seq_advance_count: 0,
            in_bad_state: false,
            p_g2b: 0.0,
            p_b2g: 1.0,
            ewma_loss: 0.0,
            ewma_burst_len: 1.0,
            current_burst_len: 0,
            recent_max_burst: 0,
            clean_streak: config.clean_hold_packets,
            loss_ring: [0; 4],
            ring_cursor: 0,
            ring_filled: 0,
            ring_losses: 0,
            total_delivered: 0,
            total_lost: 0,
        }
    }

    /// Resets tracker state back to a clean channel.
    pub fn reset(&mut self) {
        *self = Self::new(self.config);
    }

    /// Records arrival of a packet carrying 16-bit wrapping `packet_seq`.
    ///
    /// Absorbs out-of-order arrivals within `config.reorder_window` before
    /// classifying older gaps as true losses.
    #[inline]
    pub fn on_packet_seq(&mut self, seq: u16) {
        if !self.initialized {
            self.initialized = true;
            self.highest_seq = seq;
            self.rx_bitmap = 1;
            self.seq_advance_count = 1;
            return;
        }

        let diff = seq_diff(seq, self.highest_seq);
        if diff > 0 {
            let step = diff as u32;
            let reorder_w = u32::from(self.config.reorder_window);
            // Finalize every sequence slot pushed past `reorder_window`.
            if step >= 128 {
                let unfinalized = self.seq_advance_count.min(u64::from(reorder_w + 1)) as u32;
                for offset in (0..unfinalized).rev() {
                    let received = (self.rx_bitmap & (1u128 << offset)) != 0;
                    self.observe_finalized(!received);
                }
                self.observe_gap((step - 1).saturating_sub(reorder_w));
                self.rx_bitmap = 1;
                self.seq_advance_count = self.seq_advance_count.saturating_add(u64::from(step));
            } else {
                for _ in 0..step {
                    if self.seq_advance_count > u64::from(reorder_w) {
                        let received = (self.rx_bitmap & (1u128 << reorder_w)) != 0;
                        self.observe_finalized(!received);
                    }
                    self.rx_bitmap <<= 1;
                    self.seq_advance_count += 1;
                }
                self.rx_bitmap |= 1;
            }
            self.highest_seq = seq;
        } else if diff < 0 {
            let age = (-diff) as u32;
            if age < 128 {
                self.rx_bitmap |= 1u128 << age;
            }
        }
    }

    // After 256 losses the ring is all ones and the Markov chain is in
    // its bad state. Advance the remaining run without a per-packet loop.
    fn observe_gap(&mut self, lost: u32) {
        for _ in 0..lost.min(256) {
            self.observe_finalized(true);
        }
        if lost > 256 {
            let rest = lost - 256;
            self.ring_cursor = (self.ring_cursor + rest as usize) & 255;
            self.total_lost += u64::from(rest);
            self.current_burst_len = self.current_burst_len.saturating_add(rest);
            self.recent_max_burst = self.recent_max_burst.max(self.current_burst_len);
            let decay = (1.0 - self.config.ewma_alpha).powf(f64::from(rest));
            self.ewma_loss = 1.0 - (1.0 - self.ewma_loss) * decay;
            self.p_b2g *= decay;
        }
    }

    /// Directly feeds a known per-packet loss outcome (`true` = lost, `false` = delivered).
    ///
    /// Useful when integrating explicit receiver SACK bitmaps from `FeedbackAck`.
    #[inline]
    pub fn observe_finalized(&mut self, lost: bool) {
        // Update 256-packet circular loss window in O(1).
        let word = self.ring_cursor >> 6;
        let bit = 1u64 << (self.ring_cursor & 63);
        if self.ring_filled >= 256 && (self.loss_ring[word] & bit) != 0 {
            self.ring_losses = self.ring_losses.saturating_sub(1);
        }
        if lost {
            self.loss_ring[word] |= bit;
            self.ring_losses += 1;
            self.total_lost += 1;
        } else {
            self.loss_ring[word] &= !bit;
            self.total_delivered += 1;
        }
        self.ring_cursor = (self.ring_cursor + 1) & 255;
        if self.ring_filled < 256 {
            self.ring_filled += 1;
        }

        // Update 2-state Gilbert-Elliott Markov transition probabilities.
        let alpha = self.config.ewma_alpha;
        let loss_val = if lost { 1.0 } else { 0.0 };
        self.ewma_loss += alpha * (loss_val - self.ewma_loss);

        if lost {
            self.clean_streak = 0;
            self.current_burst_len = self.current_burst_len.saturating_add(1);
            if self.current_burst_len > self.recent_max_burst {
                self.recent_max_burst = self.current_burst_len;
            }
            if self.in_bad_state {
                // Remained in Bad -> Bad (burst continuation).
                self.p_b2g += alpha * (0.0 - self.p_b2g);
            } else {
                // Transition Good -> Bad.
                self.p_g2b += alpha * (1.0 - self.p_g2b);
                self.in_bad_state = true;
            }
        } else {
            self.clean_streak = self.clean_streak.saturating_add(1);
            if self.in_bad_state {
                // Transition Bad -> Good (burst ended).
                self.p_b2g += alpha * (1.0 - self.p_b2g);
                let finished_len = f64::from(self.current_burst_len.max(1));
                self.ewma_burst_len += 0.20 * (finished_len - self.ewma_burst_len);
                self.current_burst_len = 0;
                self.in_bad_state = false;
            } else {
                // Remained in Good -> Good.
                self.p_g2b += alpha * (0.0 - self.p_g2b);
            }
            if self.clean_streak >= self.config.clean_hold_packets {
                self.recent_max_burst = 0;
                if self.ring_losses == 0 {
                    self.ewma_loss *= 0.5;
                    self.ewma_burst_len = 1.0;
                }
            }
        }
    }

    /// Applies receiver-reported loss/burst metrics onto a sender-side tracker
    /// (zero allocations) so split `rx_cc -> FeedbackAck -> tx_cc` loops drive
    /// adaptive FEC parity identically to receiver-local tracking.
    #[inline]
    pub fn apply_remote_feedback(&mut self, loss_rate: f64, recent_max_burst: u32) {
        let clamped_loss = loss_rate.clamp(0.0, 1.0);
        if clamped_loss < 0.0005 && recent_max_burst == 0 {
            self.loss_ring = [0; 4];
            self.ring_losses = 0;
            self.ewma_loss = 0.0;
            self.p_g2b = 0.0;
            self.p_b2g = 1.0;
            self.ewma_burst_len = 1.0;
            self.current_burst_len = 0;
            self.recent_max_burst = 0;
            self.in_bad_state = false;
            self.clean_streak = self.config.clean_hold_packets;
            return;
        }

        self.ewma_loss = clamped_loss;
        self.recent_max_burst = recent_max_burst;
        self.clean_streak = 0;
        if recent_max_burst >= 2 {
            self.ewma_burst_len = f64::from(recent_max_burst).clamp(1.0, 64.0);
            self.p_b2g = (1.0 / self.ewma_burst_len).clamp(0.02, 1.0);
            self.p_g2b =
                ((clamped_loss * self.p_b2g) / (1.0 - clamped_loss).max(0.05)).clamp(0.0, 1.0);
        } else {
            self.ewma_burst_len = 1.0;
            self.p_b2g = 1.0;
            self.p_g2b = clamped_loss;
        }
    }

    /// Returns the exact recent loss rate over the last up to 256 finalized packets.
    #[inline]
    pub fn window_loss_rate(&self) -> f64 {
        if self.ring_filled == 0 {
            0.0
        } else {
            f64::from(self.ring_losses) / f64::from(self.ring_filled)
        }
    }

    /// Returns the effective estimated loss rate (fast-attack max of EWMA, window UCB, and Markov steady state).
    #[inline]
    pub fn estimated_loss_rate(&self) -> f64 {
        let win_p = self.window_loss_rate();
        // Upper confidence bound for finite-window binomial estimation prevents
        // premature parity undershoot during brief low-loss statistical dips.
        let win_ucb = if self.ring_losses > 0 && self.ring_filled > 0 {
            let n = f64::from(self.ring_filled);
            let se = (win_p * (1.0 - win_p) / n).sqrt();
            (win_p + 1.5 * se).min(1.0)
        } else {
            win_p
        };
        let markov = if self.p_g2b + self.p_b2g > 1e-9 {
            self.p_g2b / (self.p_g2b + self.p_b2g)
        } else {
            0.0
        };
        win_ucb
            .max(self.ewma_loss)
            .max(markov * 0.8)
            .clamp(0.0, 1.0)
    }

    /// Estimated transition probability `P(Good -> Bad)`.
    #[inline]
    pub const fn p_good_to_bad(&self) -> f64 {
        self.p_g2b
    }

    /// Estimated transition probability `P(Bad -> Good)`.
    #[inline]
    pub const fn p_bad_to_good(&self) -> f64 {
        self.p_b2g
    }

    /// Estimated mean burst loss length (`>= 1.0`).
    #[inline]
    pub fn estimated_mean_burst(&self) -> f64 {
        let from_markov = if self.p_b2g > 0.02 {
            1.0 / self.p_b2g
        } else {
            50.0
        };
        self.ewma_burst_len.max(from_markov).clamp(1.0, 64.0)
    }

    /// Peak burst length observed in the current loss episode.
    #[inline]
    pub const fn recent_max_burst(&self) -> u32 {
        self.recent_max_burst
    }

    /// Total finalized packets counted as delivered.
    #[inline]
    pub const fn total_delivered(&self) -> u64 {
        self.total_delivered
    }

    /// Total finalized packets counted as lost.
    #[inline]
    pub const fn total_lost(&self) -> u64 {
        self.total_lost
    }

    /// Returns `true` if at least one packet sequence number has been observed.
    #[inline]
    pub const fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Returns `(highest_packet_seq, sack_bitmap)` matching USP `FeedbackAck` §4.7 wire semantics:
    /// bit `i` of `sack_bitmap` is `1` iff `(highest_packet_seq - (i + 1))` was received.
    #[inline]
    pub const fn sack_snapshot(&self) -> (u16, u64) {
        (self.highest_seq, (self.rx_bitmap >> 1) as u64)
    }

    /// Computes optimal `(data_k, parity_m)` for the current channel state.
    ///
    /// - Outputs `parity_m == 0` when the link is clean (zero recent losses and expired hold).
    /// - Ramps `parity_m` immediately on the first detected loss or burst to achieve
    ///   near-100% 0-RTT FEC recovery probability.
    pub fn recommend_fec(&self, data_k: u8) -> FecRecommendation {
        let loss_rate = self.estimated_loss_rate();
        let mean_burst = self.estimated_mean_burst();

        let is_clean = self.ring_losses == 0
            && self.ewma_loss < 0.0005
            && self.recent_max_burst == 0
            && self.clean_streak >= self.config.clean_hold_packets;

        if data_k == 0
            || is_clean
            || self.config.max_parity_m == 0
            || self.config.max_overhead_ratio <= 0.0
        {
            return FecRecommendation {
                data_k,
                parity_m: 0,
                estimated_loss_rate: loss_rate,
                estimated_mean_burst: mean_burst,
            };
        }

        let k = f64::from(data_k);
        let p = loss_rate.clamp(0.001, 0.45);
        let z = self.config.fec_sigma_z;

        // Solve self-consistent binomial tail bound:
        // M >= N*p + z * sqrt(N * p * (1 - p)), where N = K + M.
        let mut n_est = k / (1.0 - p);
        let mut m_rand = 1.0_f64;
        for _ in 0..3 {
            let mu = n_est * p;
            let sigma = (n_est * p * (1.0 - p)).sqrt();
            m_rand = (mu + z * sigma).ceil();
            n_est = k + m_rand;
        }
        // Extra safety symbol when non-trivial loss is active.
        if p >= 0.01 {
            m_rand += 1.0;
        }

        // Gilbert-Elliott burst protection: cover observed peak burst + expected burst tail.
        let m_burst = if self.recent_max_burst >= 2 || mean_burst > 1.35 {
            let expected_burst_events = (n_est * self.p_g2b).max(1.0);
            let burst_tail = (expected_burst_events * mean_burst).ceil();
            (f64::from(self.recent_max_burst) + 1.0).max(burst_tail)
        } else {
            f64::from(self.recent_max_burst)
        };

        let ratio_cap = (k * self.config.max_overhead_ratio).ceil().max(1.0);
        let max_m = f64::from(self.config.max_parity_m).min(ratio_cap);
        let parity_m = m_rand.max(m_burst).clamp(1.0, max_m) as u8;

        FecRecommendation {
            data_k,
            parity_m,
            estimated_loss_rate: loss_rate,
            estimated_mean_burst: mean_burst,
        }
    }
}

/// Configuration for [`UspCc`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UspCcConfig {
    /// Link profile controlling target queueing budget (`LAN < 0.5 ms`, `Wi-Fi < 3 ms`).
    pub profile: LinkProfile,
    /// Initial target bitrate in bits per second.
    pub initial_bitrate_bps: u64,
    /// Minimum floor bitrate in bits per second.
    pub min_bitrate_bps: u64,
    /// Maximum ceiling bitrate in bits per second.
    pub max_bitrate_bps: u64,
    /// Minimum evaluation interval between full delay-gradient control updates (microseconds).
    pub control_interval_us: u64,
    /// Multiplicative decrease factor on overuse (`0.5..=0.95`).
    pub overuse_beta: f64,
    /// Additive/multiplicative probe gain per second when underusing (`0.05..=2.0`).
    pub probe_gain_per_sec: f64,
    /// Gilbert-Elliott adaptive FEC tracker configuration.
    pub loss_tracker: GilbertElliottConfig,
}

impl Default for UspCcConfig {
    fn default() -> Self {
        Self {
            profile: LinkProfile::Auto,
            initial_bitrate_bps: 30_000_000,
            min_bitrate_bps: 2_000_000,
            max_bitrate_bps: 200_000_000,
            control_interval_us: 8_000,
            overuse_beta: 0.85,
            probe_gain_per_sec: 0.45,
            loss_tracker: GilbertElliottConfig::default(),
        }
    }
}

/// Feedback summary fed back from receiver to sender (mirrors USP `FeedbackAck`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CcFeedback {
    /// Receiver timestamp (microseconds) when feedback was generated.
    pub recv_ts_us: u64,
    /// Estimated queuing delay in microseconds.
    pub queue_delay_us: f64,
    /// Estimated delay gradient slope (ms queue / ms elapsed).
    pub delay_gradient: f64,
    /// Measured receiver delivery rate in bits per second.
    pub delivery_rate_bps: u64,
    /// Estimated packet loss rate (`0.0..=1.0`).
    pub loss_rate: f64,
    /// Recent maximum consecutive burst length.
    pub recent_max_burst: u32,
}

/// Read-only snapshot of the controller's live state and encoder guidance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CcSnapshot {
    /// Current target media bitrate (bits per second).
    pub target_bitrate_bps: u64,
    /// Suggested encoder QP delta (`< 0` sharper, `> 0` compress harder to drain queue).
    pub suggested_qp_delta: i8,
    /// Current congestion detector state.
    pub state: BandwidthState,
    /// Active target queueing budget in microseconds (`<= 500` on LAN, `<= 3000` on Wi-Fi).
    pub target_queue_us: f64,
    /// EWMA-smoothed estimated queuing delay in microseconds.
    pub smoothed_queue_us: f64,
    /// Kalman-filtered inter-group delay gradient in microseconds.
    pub kalman_gradient_us: f64,
    /// OLS trendline slope of queuing delay (dimensionless: queue growth per elapsed time).
    pub trendline_slope: f64,
    /// Measured delivery rate over recent sliding window (bits per second).
    pub delivery_rate_bps: u64,
    /// Estimated packet loss rate (`0.0..=1.0`).
    pub loss_rate: f64,
    /// Estimated mean burst length.
    pub mean_burst_len: f64,
    /// Latest receiver-reported decode pipeline backlog depth (`FeedbackAck::decode_queue_depth`).
    pub decode_queue_depth: u8,
    /// Recommended frame-rate pacing divisor (`1` = full rate, `2..=4` = receiver decode backpressure).
    pub decode_fps_divisor: u8,
}

const SEND_TS_RING_SIZE: usize = 4096;
const SEND_TS_RING_MASK: usize = SEND_TS_RING_SIZE - 1;
const SEND_DELAY_MAX_VALID_US: u32 = 500_000;
/// Matches `UspCc`'s 5-second propagation floor epoch (`10 * 500_000 us`) so sustained 2–5 s
/// CPU `DamageTile`/`SettleRefine` bursts never drift sender baseline above the receiver's floor.
const SEND_BASELINE_WINDOW_US: u64 = 5_000_000;

#[derive(Debug, Clone, Copy, Default)]
struct SendTimeSlot {
    packet_seq: u16,
    block_start_seq: u16,
    block_end_seq: u16,
    capture_ts_us: u32,
    tx_ts_us: u64,
    valid: bool,
}

/// Output of [`SendTimestampTracker::calibrate_feedback`], separating sender-side
/// encode/pacer jitter from true network queuing delay (TWCC-style).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TwccCalibration {
    /// Queuing delay after removing excess sender-side encode/pacing delay above baseline.
    pub calibrated_queue_delay_us: f64,
    /// Sender-side encode/pacing spike above baseline subtracted from raw OWD (microseconds).
    pub encode_jitter_us: u32,
    /// True transport-level network RTT (`now_us - tx_ts_us`) when the echoed packet was matched.
    pub tx_rtt_us: Option<u64>,
    /// Matched sender-recorded media packet sequence when the feedback ACK referenced a recorded
    /// media packet (`None` for stale/unmatched or audio-only feedback beyond the lookback window).
    pub matched_media_seq: Option<u16>,
}

/// Zero-allocation TWCC-style sender transmit-timestamp tracker.
///
/// Records `(packet_seq, capture_ts_us, tx_ts_us)` at post-encode dispatch time so `FeedbackAck`
/// OWD measurements can be calibrated against hardware encode latency spikes (e.g., an 8 ms IDR
/// frame vs 1.5 ms steady-state P-frames) without changing the 16-byte USP wire header.
#[derive(Debug, Clone)]
pub struct SendTimestampTracker {
    slots: Box<[SendTimeSlot]>,
    baseline_send_delay_us: u32,
    window_min_send_delay_us: u32,
    window_start_ts_us: u64,
    /// EWMA matching receiver `UspCc::smoothed_queue_us` (`alpha = 0.30`, group observation
    /// `0.85 * window_min + 0.15 * latest`, stepped at the receiver's control boundaries) of
    /// sender-side transport queueing/pacing wait so pacing never poisons CC across multi-block
    /// keyframes while real network congestion above pacing wait stays completely visible.
    smoothed_pacer_wait_us: f64,
    last_pacer_step_ts_us: u64,
    last_pacer_step_wire_ts_us: u64,
    last_pacer_block_start_seq: Option<u16>,
    last_pacer_step_seq: Option<u16>,
    initialized: bool,
}

impl Default for SendTimestampTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SendTimestampTracker {
    /// Creates an empty pre-allocated transmit timestamp table (`4096` slots, zero hot-path allocs).
    pub fn new() -> Self {
        Self {
            slots: vec![SendTimeSlot::default(); SEND_TS_RING_SIZE].into_boxed_slice(),
            baseline_send_delay_us: u32::MAX,
            window_min_send_delay_us: u32::MAX,
            window_start_ts_us: 0,
            smoothed_pacer_wait_us: 0.0,
            last_pacer_step_ts_us: 0,
            last_pacer_step_wire_ts_us: 0,
            last_pacer_block_start_seq: None,
            last_pacer_step_seq: None,
            initialized: false,
        }
    }

    /// Resets all stored sequence entries and baseline delay tracking.
    pub fn reset(&mut self) {
        self.slots.fill(SendTimeSlot::default());
        self.baseline_send_delay_us = u32::MAX;
        self.window_min_send_delay_us = u32::MAX;
        self.window_start_ts_us = 0;
        self.smoothed_pacer_wait_us = 0.0;
        self.last_pacer_step_ts_us = 0;
        self.last_pacer_step_wire_ts_us = 0;
        self.last_pacer_block_start_seq = None;
        self.last_pacer_step_seq = None;
        self.initialized = false;
    }

    /// Records transmission of a single packet at monotonic timestamp `tx_ts_us`.
    #[inline]
    pub fn record_send(&mut self, packet_seq: u16, capture_ts_us: u32, tx_ts_us: u64) {
        self.record_slot(packet_seq, packet_seq, packet_seq, capture_ts_us, tx_ts_us);
    }

    #[inline]
    fn record_slot(
        &mut self,
        packet_seq: u16,
        block_start_seq: u16,
        block_end_seq: u16,
        capture_ts_us: u32,
        tx_ts_us: u64,
    ) {
        let idx = usize::from(packet_seq) & SEND_TS_RING_MASK;
        self.slots[idx] = SendTimeSlot {
            packet_seq,
            block_start_seq,
            block_end_seq,
            capture_ts_us,
            tx_ts_us,
            valid: true,
        };

        let send_delay_us = (tx_ts_us as u32).wrapping_sub(capture_ts_us);
        if send_delay_us >= SEND_DELAY_MAX_VALID_US {
            return;
        }
        if !self.initialized {
            self.initialized = true;
            self.baseline_send_delay_us = send_delay_us;
            self.window_min_send_delay_us = send_delay_us;
            self.window_start_ts_us = tx_ts_us;
            return;
        }
        if send_delay_us < self.baseline_send_delay_us {
            self.baseline_send_delay_us = send_delay_us;
        }
        if send_delay_us < self.window_min_send_delay_us {
            self.window_min_send_delay_us = send_delay_us;
        }
        if tx_ts_us.saturating_sub(self.window_start_ts_us) >= SEND_BASELINE_WINDOW_US {
            if self.window_min_send_delay_us < u32::MAX {
                self.baseline_send_delay_us = self.window_min_send_delay_us;
            }
            self.window_min_send_delay_us = send_delay_us;
            self.window_start_ts_us = tx_ts_us;
        }
    }

    /// Records a contiguous FEC block `[start_seq, start_seq + count)` sharing a single wire
    /// `frame_id` and sent together at `tx_ts_us`.
    #[inline]
    pub fn record_range(
        &mut self,
        start_seq: u16,
        count: usize,
        capture_ts_us: u32,
        tx_ts_us: u64,
    ) {
        let clamped = count.min(SEND_TS_RING_SIZE);
        if clamped == 0 {
            return;
        }
        let end_seq = start_seq.wrapping_add((clamped - 1) as u16);
        for offset in 0..clamped {
            self.record_slot(
                start_seq.wrapping_add(offset as u16),
                start_seq,
                end_seq,
                capture_ts_us,
                tx_ts_us,
            );
        }
    }

    /// Resolves `(matched_seq, window_min_seq, is_block_eof)` for the most recent media packet at
    /// or up to 16 packets behind `highest_packet_seq` matching `echo_capture_ts_us`.
    ///
    /// `window_min_seq` tracks the start of the active receiver control window (per-block
    /// `block_start_seq`, advanced past `last_pacer_step_seq` when a long block already stepped
    /// at its opening `frame_changed` boundary).
    #[inline]
    pub fn resolve_matching_group(
        &self,
        highest_packet_seq: u16,
        echo_capture_ts_us: u32,
    ) -> Option<(u16, u16)> {
        for back in 0u16..=16 {
            let seq = highest_packet_seq.wrapping_sub(back);
            let slot = self.slots[usize::from(seq) & SEND_TS_RING_MASK];
            if slot.valid && slot.packet_seq == seq && slot.capture_ts_us == echo_capture_ts_us {
                let mut win_start = slot.block_start_seq;
                if let Some(prev_step) = self.last_pacer_step_seq {
                    let next_after_step = prev_step.wrapping_add(1);
                    if seq_diff(next_after_step, win_start) > 0
                        && seq_diff(next_after_step, seq) <= 0
                    {
                        win_start = next_after_step;
                    }
                }
                return Some((seq, win_start));
            }
        }
        None
    }

    #[inline]
    fn slot_encode_jitter_us(&self, slot: SendTimeSlot) -> u32 {
        let send_delay_us = (slot.tx_ts_us as u32).wrapping_sub(slot.capture_ts_us);
        if self.initialized
            && send_delay_us < SEND_DELAY_MAX_VALID_US
            && self.baseline_send_delay_us < SEND_DELAY_MAX_VALID_US
        {
            send_delay_us.saturating_sub(self.baseline_send_delay_us)
        } else {
            0
        }
    }

    /// Calibrates receiver-reported `raw_queue_delay_us` by subtracting excess sender-side
    /// encode/pacing delay observed for `(highest_packet_seq, echo_capture_ts_us)`.
    #[inline]
    pub fn calibrate_feedback(
        &self,
        highest_packet_seq: u16,
        echo_capture_ts_us: u32,
        raw_queue_delay_us: f64,
        now_us: u64,
    ) -> TwccCalibration {
        let idx = usize::from(highest_packet_seq) & SEND_TS_RING_MASK;
        let slot = self.slots[idx];
        if !slot.valid
            || slot.packet_seq != highest_packet_seq
            || slot.capture_ts_us != echo_capture_ts_us
        {
            return TwccCalibration {
                calibrated_queue_delay_us: raw_queue_delay_us.max(0.0),
                encode_jitter_us: 0,
                tx_rtt_us: None,
                matched_media_seq: None,
            };
        }

        let tx_rtt_us = Some(now_us.saturating_sub(slot.tx_ts_us));
        let encode_jitter_us = self.slot_encode_jitter_us(slot);
        let calibrated = (raw_queue_delay_us - f64::from(encode_jitter_us)).max(0.0);
        TwccCalibration {
            calibrated_queue_delay_us: calibrated,
            encode_jitter_us,
            tx_rtt_us,
            matched_media_seq: Some(highest_packet_seq),
        }
    }

    #[inline]
    fn min_sender_delay_in_range<F>(
        &self,
        from_seq: u16,
        to_seq: u16,
        fallback: u32,
        tx_wait_us: &F,
    ) -> u32
    where
        F: Fn(u16) -> Option<u32>,
    {
        let span = seq_diff(to_seq, from_seq);
        if span < 0 {
            return fallback;
        }
        let steps = (span as usize).min(511);
        let mut min_d = u32::MAX;
        for off in 0..=steps {
            let s = from_seq.wrapping_add(off as u16);
            let sl = self.slots[usize::from(s) & SEND_TS_RING_MASK];
            if sl.valid && sl.packet_seq == s {
                let d = self
                    .slot_encode_jitter_us(sl)
                    .saturating_add(tx_wait_us(s).unwrap_or(0));
                if d < min_d {
                    min_d = d;
                }
            }
        }
        if min_d == u32::MAX { fallback } else { min_d }
    }

    #[inline]
    fn apply_pacer_control_step<F>(
        &mut self,
        block_start_seq: u16,
        step_seq: u16,
        step_delay_us: u32,
        step_wire_tx_us: u64,
        now_us: u64,
        tx_wait_us: &F,
    ) where
        F: Fn(u16) -> Option<u32>,
    {
        let win_start = match self.last_pacer_step_seq {
            Some(prev) if seq_diff(step_seq, prev) > 0 && seq_diff(step_seq, prev) <= 512 => {
                prev.wrapping_add(1)
            }
            _ => block_start_seq,
        };
        let min_d = self.min_sender_delay_in_range(win_start, step_seq, step_delay_us, tx_wait_us);
        let obs_sender_delay_us = 0.85 * f64::from(min_d) + 0.15 * f64::from(step_delay_us);
        self.smoothed_pacer_wait_us += 0.30 * (obs_sender_delay_us - self.smoothed_pacer_wait_us);
        self.last_pacer_block_start_seq = Some(block_start_seq);
        self.last_pacer_step_seq = Some(step_seq);
        self.last_pacer_step_wire_ts_us = step_wire_tx_us;
        self.last_pacer_step_ts_us = now_us;
    }

    /// Calibrates receiver-reported `raw_queue_delay_us` against BOTH pre-pacer encode latency
    /// spikes AND transport pacing wait inside one unified receiver-matched estimator
    /// (`obs = 0.85 * min_delay_in_window + 0.15 * step_delay`, smoothed with `alpha = 0.30` at the
    /// exact `(frame_changed || is_eof) && dt >= receiver_control_interval_us` wire-departure
    /// boundaries used by `UspCc::on_packet_received`).
    ///
    /// Folding `slot_encode_jitter_us(s) + tx_wait_us(s)` together into the EWMA mirrors the
    /// receiver's exact queuing filter across mixed fast GPU video frames (`~2 ms`) and slower CPU
    /// `DamageTile`/`SettleRefine` readback frames (`15–40 ms`), preventing residual EWMA tails from
    /// looking like synthetic network queues while preserving genuine network congestion
    /// (`min(a + b) >= min(a) + min(b)`).
    #[inline]
    pub fn calibrate_feedback_with_tx_wait<F>(
        &mut self,
        highest_packet_seq: u16,
        echo_capture_ts_us: u32,
        raw_queue_delay_us: f64,
        receiver_control_interval_us: u64,
        now_us: u64,
        tx_wait_us: F,
    ) -> TwccCalibration
    where
        F: Fn(u16) -> Option<u32>,
    {
        let Some((matched_seq, _)) =
            self.resolve_matching_group(highest_packet_seq, echo_capture_ts_us)
        else {
            let residual_pacer_us = if self.smoothed_pacer_wait_us > 0.0
                && now_us.saturating_sub(self.last_pacer_step_ts_us) <= 1_000_000
            {
                self.smoothed_pacer_wait_us
            } else {
                0.0
            };
            let calibrated = (raw_queue_delay_us - residual_pacer_us).max(0.0);
            return TwccCalibration {
                calibrated_queue_delay_us: calibrated,
                encode_jitter_us: residual_pacer_us.round().min(f64::from(u32::MAX)) as u32,
                tx_rtt_us: None,
                matched_media_seq: None,
            };
        };

        let slot = self.slots[usize::from(matched_seq) & SEND_TS_RING_MASK];
        let latest_wait_us = tx_wait_us(matched_seq).unwrap_or(0);
        let wire_tx_ts_us = slot.tx_ts_us.saturating_add(u64::from(latest_wait_us));
        let tx_rtt_us = Some(now_us.saturating_sub(wire_tx_ts_us));
        let latest_delay_us = self
            .slot_encode_jitter_us(slot)
            .saturating_add(latest_wait_us);

        // Step A: replicate `UspCc::on_packet_received`'s `frame_changed && dt >= ctrl_interval`
        // step on the first packet of this block whose wire departure crossed the control cadence.
        if self.last_pacer_block_start_seq != Some(slot.block_start_seq) {
            let span = seq_diff(matched_seq, slot.block_start_seq);
            if span >= 0 {
                let steps = (span as usize).min(511);
                for off in 0..=steps {
                    let s = slot.block_start_seq.wrapping_add(off as u16);
                    let sl = self.slots[usize::from(s) & SEND_TS_RING_MASK];
                    if !sl.valid || sl.packet_seq != s {
                        continue;
                    }
                    let w = tx_wait_us(s).unwrap_or(0);
                    let w_tx = sl.tx_ts_us.saturating_add(u64::from(w));
                    if self.last_pacer_step_wire_ts_us == 0
                        || w_tx.saturating_sub(self.last_pacer_step_wire_ts_us)
                            >= receiver_control_interval_us
                    {
                        let step_delay_us = self.slot_encode_jitter_us(sl).saturating_add(w);
                        self.apply_pacer_control_step(
                            slot.block_start_seq,
                            s,
                            step_delay_us,
                            w_tx,
                            now_us,
                            &tx_wait_us,
                        );
                        break;
                    }
                }
            }
        }

        // Step B: replicate `UspCc::on_packet_received`'s `is_eof && dt >= ctrl_interval` step
        // when the ACK reaches the block's final packet.
        if matched_seq == slot.block_end_seq
            && self.last_pacer_step_seq != Some(matched_seq)
            && (self.last_pacer_step_wire_ts_us == 0
                || wire_tx_ts_us.saturating_sub(self.last_pacer_step_wire_ts_us)
                    >= receiver_control_interval_us)
        {
            self.apply_pacer_control_step(
                slot.block_start_seq,
                matched_seq,
                latest_delay_us,
                wire_tx_ts_us,
                now_us,
                &tx_wait_us,
            );
        }

        let total_sender_jitter_us = self.smoothed_pacer_wait_us;
        let calibrated = (raw_queue_delay_us - total_sender_jitter_us).max(0.0);
        TwccCalibration {
            calibrated_queue_delay_us: calibrated,
            encode_jitter_us: total_sender_jitter_us.round().min(f64::from(u32::MAX)) as u32,
            tx_rtt_us,
            matched_media_seq: Some(matched_seq),
        }
    }
}

const TREND_WINDOW: usize = 16;

#[derive(Debug, Clone, Copy, Default)]
struct TrendSample {
    t_ms: f64,
    q_ms: f64,
}

/// USP-CC Delay-Gradient Zero-Queue Congestion Controller with integrated
/// Gilbert-Elliott adaptive FEC tracker.
#[derive(Debug, Clone)]
pub struct UspCc {
    config: UspCcConfig,
    loss_tracker: GilbertElliottTracker,

    // Bitrate & QP control state:
    target_bitrate_bps: u64,
    suggested_qp_delta: i8,
    state: BandwidthState,
    last_cut_ts_us: u64,
    last_overuse_sample_ts_us: u64,
    prev_smoothed_queue_us: f64,
    overuse_streak: u8,

    // Clock-offset-free OWD & queuing delay estimator:
    owd_initialized: bool,
    owd_anchor_u32: u32,
    min_rel_owd_us: i64,
    window_min_owd_us: i64,
    prev_window_min_owd_us: i64,
    window_min_reset_ts_us: u64,
    epoch_min_owd_us: i64,
    floor_windows_elapsed: u8,
    smoothed_queue_us: f64,
    jitter_floor_us: f64,
    target_queue_us: f64,

    // Packet-group tracking for Kalman + OLS trendline:
    last_group_frame_id: u32,
    last_group_send_ts_u32: u32,
    last_group_recv_ts_us: u64,
    last_control_ts_us: u64,
    group_min_queue_us: f64,

    // 1D Kalman filter state for inter-group delay gradient:
    kalman_gradient_us: f64,
    kalman_p: f64,
    kalman_r_var: f64,

    // Fixed-size circular buffer for OLS trendline (zero heap allocation):
    trend_origin_ts_us: u64,
    trend_ring: [TrendSample; TREND_WINDOW],
    trend_head: usize,
    trend_len: usize,
    trendline_slope: f64,

    // Sliding delivery-rate measurement:
    rate_window_start_us: u64,
    rate_window_bytes: u64,
    rate_window_packets: u32,
    delivery_rate_bps: u64,
    app_limited: bool,

    // Receiver decode-pipeline backpressure state (`FeedbackAck::decode_queue_depth`):
    decode_queue_depth: u8,
    decode_backlog_streak: u8,
    decode_clean_streak: u8,
    decode_fps_divisor: u8,
}

impl Default for UspCc {
    fn default() -> Self {
        Self::new(UspCcConfig::default())
    }
}

impl UspCc {
    /// Creates a new congestion controller with zero heap allocations.
    pub fn new(config: UspCcConfig) -> Self {
        let initial_target_queue_us = match config.profile {
            LinkProfile::Lan | LinkProfile::Auto => 400.0,
            LinkProfile::Wifi => 1_800.0,
            LinkProfile::WanRelay => 30_000.0,
        };
        let initial_bitrate = config
            .initial_bitrate_bps
            .clamp(config.min_bitrate_bps, config.max_bitrate_bps);

        Self {
            config,
            loss_tracker: GilbertElliottTracker::new(config.loss_tracker),
            target_bitrate_bps: initial_bitrate,
            suggested_qp_delta: 0,
            state: BandwidthState::Normal,
            last_cut_ts_us: 0,
            last_overuse_sample_ts_us: 0,
            prev_smoothed_queue_us: 0.0,
            overuse_streak: 0,
            owd_initialized: false,
            owd_anchor_u32: 0,
            min_rel_owd_us: 0,
            window_min_owd_us: i64::MAX,
            prev_window_min_owd_us: i64::MAX,
            window_min_reset_ts_us: 0,
            epoch_min_owd_us: i64::MAX,
            floor_windows_elapsed: 0,
            smoothed_queue_us: 0.0,
            jitter_floor_us: 0.0,
            target_queue_us: initial_target_queue_us,
            last_group_frame_id: 0,
            last_group_send_ts_u32: 0,
            last_group_recv_ts_us: 0,
            last_control_ts_us: 0,
            group_min_queue_us: f64::INFINITY,
            kalman_gradient_us: 0.0,
            kalman_p: 100.0,
            kalman_r_var: 250.0,
            trend_origin_ts_us: 0,
            trend_ring: [TrendSample::default(); TREND_WINDOW],
            trend_head: 0,
            trend_len: 0,
            trendline_slope: 0.0,
            rate_window_start_us: 0,
            rate_window_bytes: 0,
            rate_window_packets: 0,
            delivery_rate_bps: initial_bitrate,
            app_limited: false,
            decode_queue_depth: 0,
            decode_backlog_streak: 0,
            decode_clean_streak: 0,
            decode_fps_divisor: 1,
        }
    }

    /// Hot-path per-packet observation (`O(1)`, zero allocations).
    ///
    /// Updates the Gilbert-Elliott loss/burst tracker, relative OWD queuing
    /// delay, and delivery-rate accumulator on every packet; runs the full
    /// Kalman + OLS trendline bitrate update once per frame/control interval.
    #[inline]
    pub fn on_packet_received(&mut self, meta: PacketMeta, recv_ts_us: u64, payload_bytes: usize) {
        self.loss_tracker.on_packet_seq(meta.packet_seq);
        self.on_packet_timing_and_rate(meta, recv_ts_us, payload_bytes);
    }

    /// Updates relative OWD queuing delay, delivery-rate EWMA, and Kalman/OLS trendline
    /// WITHOUT mutating `self.loss_tracker` (used when sequence admission is deferred for
    /// priority-preempting packets such as `BlitOp` or small interactive `DamageTile`).
    #[inline]
    pub fn on_packet_timing_and_rate(
        &mut self,
        meta: PacketMeta,
        recv_ts_us: u64,
        payload_bytes: usize,
    ) {

        let recv_u32 = recv_ts_us as u32;
        if !self.owd_initialized {
            self.owd_initialized = true;
            self.owd_anchor_u32 = recv_u32.wrapping_sub(meta.capture_ts_us);
            self.min_rel_owd_us = 0;
            self.window_min_owd_us = 0;
            self.prev_window_min_owd_us = 0;
            self.epoch_min_owd_us = 0;
            self.floor_windows_elapsed = 0;
            self.window_min_reset_ts_us = recv_ts_us;
            self.last_group_frame_id = meta.frame_id_u24();
            self.last_group_send_ts_u32 = meta.capture_ts_us;
            self.last_group_recv_ts_us = recv_ts_us;
            self.last_control_ts_us = recv_ts_us;
            self.trend_origin_ts_us = recv_ts_us;
            self.rate_window_start_us = recv_ts_us;
            self.rate_window_bytes = payload_bytes as u64;
            self.rate_window_packets = 1;
            return;
        }

        // Clock-offset-independent relative OWD in signed microseconds.
        let rel_owd_us = i64::from(
            recv_u32
                .wrapping_sub(meta.capture_ts_us)
                .wrapping_sub(self.owd_anchor_u32)
                .cast_signed(),
        );
        if rel_owd_us < self.min_rel_owd_us {
            self.min_rel_owd_us = rel_owd_us;
        }
        if rel_owd_us < self.window_min_owd_us {
            self.window_min_owd_us = rel_owd_us;
        }
        // Rotate 500 ms propagation+serialization floor sub-window:
        // - If two consecutive 500 ms sub-windows share the same OWD floor (within 50 us,
        //   shift <= 2 ms), recalibrate immediately (handles link-speed serialization shifts like
        //   1 Gbps -> 20 Mbps even with jitter or 1-MTU pacing bursts).
        // - Every 10 sub-windows (5 s), unconditionally refresh from the 5 s minimum to track clock skew.
        if recv_ts_us.saturating_sub(self.window_min_reset_ts_us) >= 500_000 {
            if self.window_min_owd_us < self.epoch_min_owd_us {
                self.epoch_min_owd_us = self.window_min_owd_us;
            }
            self.floor_windows_elapsed = self.floor_windows_elapsed.saturating_add(1);

            let stable_floor = self.prev_window_min_owd_us != i64::MAX
                && self.window_min_owd_us.abs_diff(self.prev_window_min_owd_us) <= 50
                && self.window_min_owd_us.saturating_sub(self.min_rel_owd_us) <= 2_000;
            if stable_floor {
                self.min_rel_owd_us = self.window_min_owd_us;
                self.epoch_min_owd_us = self.window_min_owd_us;
                self.floor_windows_elapsed = 0;
            } else if self.floor_windows_elapsed >= 10 {
                self.min_rel_owd_us = self.epoch_min_owd_us;
                self.epoch_min_owd_us = rel_owd_us;
                self.floor_windows_elapsed = 0;
            }

            self.prev_window_min_owd_us = self.window_min_owd_us;
            self.window_min_owd_us = rel_owd_us;
            self.window_min_reset_ts_us = recv_ts_us;
        }

        let queue_us = (rel_owd_us - self.min_rel_owd_us).max(0) as f64;
        if queue_us < self.group_min_queue_us {
            self.group_min_queue_us = queue_us;
        }

        // Fast delivery-rate window (50 ms).
        self.rate_window_bytes += payload_bytes as u64;
        self.rate_window_packets = self.rate_window_packets.saturating_add(1);
        let rate_dt = recv_ts_us.saturating_sub(self.rate_window_start_us);
        if rate_dt >= 50_000 {
            let measured_bps = (self.rate_window_bytes.saturating_mul(8_000_000)) / rate_dt;
            // Application-limited sparse desktop windows (e.g. idle screen or slow typing with
            // low packet rate and healthy queue) do not reflect link capacity; avoid crashing the
            // EWMA delivery-rate estimate down into the floor where the next burst would collapse.
            let app_limited_sparse = self.rate_window_packets < 12
                && queue_us < self.target_queue_us
                && self.smoothed_queue_us < self.target_queue_us;
            self.app_limited = app_limited_sparse;
            if self.delivery_rate_bps == 0 {
                self.delivery_rate_bps = measured_bps;
            } else if measured_bps < self.delivery_rate_bps {
                if app_limited_sparse {
                    self.delivery_rate_bps = (self.delivery_rate_bps * 19 + measured_bps) / 20;
                } else {
                    // Fast downward tracking on real bandwidth drop.
                    self.delivery_rate_bps = (self.delivery_rate_bps * 3 + measured_bps * 7) / 10;
                }
            } else {
                self.delivery_rate_bps = (self.delivery_rate_bps * 7 + measured_bps * 3) / 10;
            }
            self.rate_window_start_us = recv_ts_us;
            self.rate_window_bytes = 0;
            self.rate_window_packets = 0;
        }

        // Trigger full Kalman + trendline control step at frame boundaries or control_interval_us.
        let frame_changed = meta.frame_id_u24() != self.last_group_frame_id;
        let is_eof = (meta.flags & FLAG_END_OF_FRAME) != 0;
        let dt_control = recv_ts_us.saturating_sub(self.last_control_ts_us);
        if (frame_changed || is_eof) && dt_control >= self.config.control_interval_us {
            self.run_control_step(
                meta.frame_id_u24(),
                meta.capture_ts_us,
                recv_ts_us,
                queue_us,
            );
        }
    }

    /// Cold-ish per-frame/interval Kalman + OLS trendline update and bitrate controller.
    fn run_control_step(
        &mut self,
        frame_id: u32,
        send_ts_u32: u32,
        recv_ts_us: u64,
        latest_queue_us: f64,
    ) {
        let send_delta_us = f64::from(
            send_ts_u32
                .wrapping_sub(self.last_group_send_ts_u32)
                .cast_signed(),
        );
        let recv_delta_us = recv_ts_us.saturating_sub(self.last_group_recv_ts_us) as f64;
        let dt_us = recv_ts_us.saturating_sub(self.last_control_ts_us);

        // Inter-group delay delta (positive = queue growing).
        let delay_delta_us = if send_delta_us > 0.0 && send_delta_us < 1_000_000.0 {
            recv_delta_us - send_delta_us
        } else {
            0.0
        };

        // 1D Kalman update on inter-group delay gradient.
        let q_noise = 10.0; // process noise variance (us^2)
        let p_pred = self.kalman_p + q_noise;
        let innovation = delay_delta_us - self.kalman_gradient_us;
        self.kalman_r_var =
            (0.9 * self.kalman_r_var + 0.1 * innovation * innovation).clamp(25.0, 25_000_000.0);
        let gain = p_pred / (p_pred + self.kalman_r_var);
        self.kalman_gradient_us += gain * innovation;
        self.kalman_p = (1.0 - gain) * p_pred;

        // Standing-queue estimator (LEDBAT/Copa min-filter within each packet group):
        // symmetric random jitter bounces around the floor while real bottleneck
        // queueing lifts the entire group's minimum OWD.
        self.prev_smoothed_queue_us = self.smoothed_queue_us;
        let min_q = if self.group_min_queue_us.is_finite() {
            self.group_min_queue_us
        } else {
            latest_queue_us
        };
        let obs_queue_us = 0.85 * min_q + 0.15 * latest_queue_us;
        self.group_min_queue_us = f64::INFINITY;
        self.smoothed_queue_us += 0.30 * (obs_queue_us - self.smoothed_queue_us);

        // Auto-detect LAN vs Wi-Fi jitter floor when profile == Auto.
        if self.config.profile == LinkProfile::Auto {
            let abs_delta = delay_delta_us.abs().min(5_000.0);
            self.jitter_floor_us += 0.05 * (abs_delta - self.jitter_floor_us);
            self.target_queue_us = if self.jitter_floor_us > 700.0 {
                1_800.0
            } else {
                400.0
            };
        }

        // Push into 16-sample OLS trendline ring and compute slope.
        let elapsed_ms = recv_ts_us.saturating_sub(self.trend_origin_ts_us) as f64 / 1000.0;
        self.trend_ring[self.trend_head] = TrendSample {
            t_ms: elapsed_ms,
            q_ms: self.smoothed_queue_us / 1000.0,
        };
        self.trend_head = (self.trend_head + 1) % TREND_WINDOW;
        if self.trend_len < TREND_WINDOW {
            self.trend_len += 1;
        }
        self.trendline_slope = self.compute_trendline_slope();

        self.apply_rate_control(dt_us, recv_ts_us);

        self.last_group_frame_id = frame_id;
        self.last_group_send_ts_u32 = send_ts_u32;
        self.last_group_recv_ts_us = recv_ts_us;
        self.last_control_ts_us = recv_ts_us;
    }

    /// Applies sender-side delay & delivery-rate feedback WITHOUT mutating the local
    /// Gilbert-Elliott loss tracker (use when exact wire SACK bitmaps already drive
    /// [`Self::loss_tracker_mut`] directly, avoiding `clean_streak` reset / parity latch).
    #[inline]
    pub fn on_rate_feedback(
        &mut self,
        recv_ts_us: u64,
        queue_delay_us: f64,
        delay_gradient: f64,
        delivery_rate_bps: u64,
    ) {
        let dt_us = if self.last_control_ts_us == 0 {
            self.config.control_interval_us
        } else {
            recv_ts_us.saturating_sub(self.last_control_ts_us)
        };
        self.prev_smoothed_queue_us = self.smoothed_queue_us;
        self.smoothed_queue_us = queue_delay_us.max(0.0);
        self.trendline_slope = delay_gradient;
        if delivery_rate_bps > 0 {
            self.delivery_rate_bps = delivery_rate_bps;
        }
        self.apply_rate_control(dt_us, recv_ts_us);
        self.last_control_ts_us = recv_ts_us;
    }

    /// Moves the target for a caller that judged the path itself, from its own packets.
    ///
    /// `delivered_bps` is what the path carried in the judged window. While packets wait on the
    /// path that is its capacity, so an overused path drops to just below it and no further.
    pub fn on_path_state(&mut self, now_us: u64, state: BandwidthState, delivered_bps: u64) {
        let dt_us = if self.last_control_ts_us == 0 {
            self.config.control_interval_us
        } else {
            now_us.saturating_sub(self.last_control_ts_us)
        };
        self.last_control_ts_us = now_us;
        self.delivery_rate_bps = delivered_bps;
        self.state = state;
        match state {
            BandwidthState::Overusing => {
                let floor = self.config.min_bitrate_bps;
                let drain = (delivered_bps / 25 * 22).max(self.target_bitrate_bps / 2);
                self.target_bitrate_bps = drain.max(floor).min(self.target_bitrate_bps);
                self.last_cut_ts_us = now_us;
            }
            // Hold while the receiver's decode queue is backed up.
            BandwidthState::Underusing if self.decode_fps_divisor == 1 => {
                self.probe_up((dt_us as f64 / 1_000_000.0).clamp(0.0, 0.25));
            }
            _ => self.state = BandwidthState::Normal,
        }
    }

    fn probe_up(&mut self, dt_sec: f64) {
        let mult_inc = (self.target_bitrate_bps as f64) * self.config.probe_gain_per_sec * dt_sec;
        let add_inc = 1_200_000.0 * dt_sec; // minimum 1.2 Mbps/s smooth additive recovery
        let next_bps = self
            .target_bitrate_bps
            .saturating_add(mult_inc.max(add_inc) as u64);
        self.target_bitrate_bps =
            next_bps.clamp(self.config.min_bitrate_bps, self.config.max_bitrate_bps);
    }

    /// Applies sender-side feedback received in a USP `FeedbackAck` packet.
    ///
    /// Propagates delay gradient, delivery rate, loss rate, and burst telemetry
    /// into the bitrate controller and adaptive FEC tracker with zero heap allocations.
    pub fn on_feedback(&mut self, fb: CcFeedback) {
        self.loss_tracker
            .apply_remote_feedback(fb.loss_rate, fb.recent_max_burst);
        self.on_rate_feedback(
            fb.recv_ts_us,
            fb.queue_delay_us,
            fb.delay_gradient,
            fb.delivery_rate_bps,
        );
    }

    /// Computes ordinary least-squares slope of `q_ms` over `t_ms` in the ring window.
    fn compute_trendline_slope(&self) -> f64 {
        if self.trend_len < 3 {
            return 0.0;
        }
        let n = self.trend_len as f64;
        let mut sum_t = 0.0;
        let mut sum_q = 0.0;
        for sample in &self.trend_ring[..self.trend_len] {
            sum_t += sample.t_ms;
            sum_q += sample.q_ms;
        }
        let mean_t = sum_t / n;
        let mean_q = sum_q / n;

        let mut num = 0.0;
        let mut den = 0.0;
        for sample in &self.trend_ring[..self.trend_len] {
            let dt = sample.t_ms - mean_t;
            num += dt * (sample.q_ms - mean_q);
            den += dt * dt;
        }
        if den <= 1e-9 { 0.0 } else { num / den }
    }

    /// Zero-queue bitrate and QP control law.
    fn apply_rate_control(&mut self, dt_us: u64, now_us: u64) {
        let dt_sec = (dt_us as f64 / 1_000_000.0).clamp(0.0, 0.25);
        let q = self.smoothed_queue_us;
        let budget = self.target_queue_us;

        let is_wan_relay = self.config.profile == LinkProfile::WanRelay;
        let overusing = q > budget
            || (self.trendline_slope > 0.05 && q > 0.35 * budget)
            || (!is_wan_relay && self.kalman_gradient_us > 0.25 * budget && q > 0.30 * budget);
        let underusing = q < 0.45 * budget && self.trendline_slope <= 0.015;

        if overusing {
            let entering_overuse = self.state != BandwidthState::Overusing;
            self.state = BandwidthState::Overusing;
            let min_streak_gap_us = if is_wan_relay {
                (self.config.control_interval_us / 2).clamp(50_000, 125_000)
            } else {
                (self.config.control_interval_us / 2).clamp(15_000, 40_000)
            };
            if self.overuse_streak == 0
                || now_us.saturating_sub(self.last_overuse_sample_ts_us) >= min_streak_gap_us
            {
                self.overuse_streak = self.overuse_streak.saturating_add(1);
                self.last_overuse_sample_ts_us = now_us;
            }
            let queue_growing =
                q > self.prev_smoothed_queue_us + 20.0 || self.trendline_slope > 0.02;
            let since_last_cut = now_us.saturating_sub(self.last_cut_ts_us);
            let (grow_cooldown_us, sustained_cooldown_us) = if is_wan_relay {
                let grow = self.config.control_interval_us.max(250_000);
                let sustained = grow.saturating_mul(2).max(500_000);
                (grow, sustained)
            } else {
                (60_000, 180_000)
            };
            let should_cut = (entering_overuse && (!is_wan_relay || since_last_cut >= grow_cooldown_us))
                || (queue_growing && since_last_cut >= grow_cooldown_us)
                || (q > 3.0 * budget && since_last_cut >= sustained_cooldown_us);

            if should_cut {
                let stepped = ((self.target_bitrate_bps as f64) * self.config.overuse_beta) as u64;
                let next_bps = if self.delivery_rate_bps > 0 {
                    // Anchor toward 88% of measured bottleneck delivery rate on initial step-down
                    // so a 1 Gbps -> 20 Mbps drop drains immediately without spiraling below capacity.
                    // Protect application-limited sparse desktop streams (where recent idle delivery
                    // rate sits far below target bitrate, or packet-driven windows flagged sparse
                    // traffic) from collapsing straight to `min_bitrate_bps` on a single transient
                    // burst: require sustained standing queue (`streak >= 2` and `q > 2.5 * budget`)
                    // before anchoring down to a low delivery rate.
                    let drain_target = ((self.delivery_rate_bps as f64) * 0.88) as u64;
                    let sparse_floor_bps = self.config.min_bitrate_bps.saturating_mul(2);
                    let looks_app_limited = self.app_limited
                        || self.delivery_rate_bps <= sparse_floor_bps
                        || self.delivery_rate_bps.saturating_mul(4) < self.target_bitrate_bps;
                    let anchor_allowed = if is_wan_relay {
                        self.overuse_streak >= 2
                            && q > 2.5 * budget
                            && self.delivery_rate_bps >= self.config.min_bitrate_bps
                    } else if looks_app_limited {
                        self.overuse_streak >= 2 && q > 2.5 * budget
                    } else {
                        q > 1.5 * budget
                    };
                    if anchor_allowed && self.target_bitrate_bps > drain_target {
                        stepped.min(drain_target)
                    } else {
                        stepped
                    }
                } else {
                    stepped
                };
                self.target_bitrate_bps =
                    next_bps.clamp(self.config.min_bitrate_bps, self.config.max_bitrate_bps);
                self.last_cut_ts_us = now_us;
            }
            let max_qp_delta = if is_wan_relay { 6 } else { 8 };
            self.suggested_qp_delta = (self.suggested_qp_delta + 2).min(max_qp_delta);
        } else if underusing {
            self.overuse_streak = 0;
            if self.decode_fps_divisor > 1 {
                // Hold steady instead of probing upward while receiver decode queue is backed up.
                self.state = BandwidthState::Normal;
            } else {
                self.state = BandwidthState::Underusing;
                self.probe_up(dt_sec);
                self.suggested_qp_delta = (self.suggested_qp_delta - 1).max(-4);
            }
        } else {
            self.overuse_streak = 0;
            self.state = BandwidthState::Normal;
            if self.suggested_qp_delta > 0 {
                self.suggested_qp_delta -= 1;
            } else if self.suggested_qp_delta < 0 {
                self.suggested_qp_delta += 1;
            }
        }
    }

    /// Returns the current recommended FEC geometry for a frame with `data_k` source symbols.
    #[inline]
    pub fn recommend_fec(&self, data_k: u8) -> FecRecommendation {
        self.loss_tracker.recommend_fec(data_k)
    }

    /// Borrows the embedded Gilbert-Elliott loss tracker.
    #[inline]
    pub const fn loss_tracker(&self) -> &GilbertElliottTracker {
        &self.loss_tracker
    }

    /// Mutably borrows the embedded Gilbert-Elliott loss tracker (e.g. for explicit SACK updates).
    #[inline]
    pub fn loss_tracker_mut(&mut self) -> &mut GilbertElliottTracker {
        &mut self.loss_tracker
    }

    /// Returns current target media bitrate in bits per second.
    #[inline]
    pub const fn target_bitrate_bps(&self) -> u64 {
        self.target_bitrate_bps
    }

    /// Returns active target standing-queue threshold in microseconds.
    #[inline]
    pub const fn target_queue_us(&self) -> f64 {
        self.target_queue_us
    }

    /// Updates receiver decode-pipeline backpressure state from `FeedbackAck::decode_queue_depth`.
    ///
    /// Sustained receiver backlog (`depth >= 3`) smoothly scales up `decode_fps_divisor` (`1..=4`)
    /// so slow decoders receive paced frame drops rather than unbounded multi-frame lag, and
    /// clears cleanly after a hysteresis window of `depth <= 1`.
    #[inline]
    pub fn on_decode_queue_depth(&mut self, depth: u8) {
        self.decode_queue_depth = depth;
        if depth >= 5 {
            self.decode_clean_streak = 0;
            self.decode_backlog_streak = self.decode_backlog_streak.saturating_add(1);
            if self.decode_backlog_streak >= 2 {
                self.decode_fps_divisor = (self.decode_fps_divisor + 1).min(4);
                self.decode_backlog_streak = 0;
            }
        } else if depth >= 3 {
            self.decode_clean_streak = 0;
            self.decode_backlog_streak = self.decode_backlog_streak.saturating_add(1);
            if self.decode_backlog_streak >= 3 {
                self.decode_fps_divisor = (self.decode_fps_divisor + 1).min(3);
                self.decode_backlog_streak = 0;
            }
        } else if depth <= 1 {
            self.decode_backlog_streak = 0;
            self.decode_clean_streak = self.decode_clean_streak.saturating_add(1);
            if self.decode_clean_streak >= 8 && self.decode_fps_divisor > 1 {
                self.decode_fps_divisor -= 1;
                self.decode_clean_streak = 0;
            }
        } else {
            // depth == 2: neutral hold band; prevent flapping.
            self.decode_backlog_streak = 0;
        }
    }

    /// Returns the most recently reported receiver decode queue depth.
    #[inline]
    pub const fn decode_queue_depth(&self) -> u8 {
        self.decode_queue_depth
    }

    /// Returns the recommended frame-rate divisor (`1` = full rate, `2..=4` = backpressure pacing).
    #[inline]
    pub const fn recommended_fps_divisor(&self) -> u8 {
        self.decode_fps_divisor
    }

    /// Returns `true` when receiver decode backpressure is actively throttling frame cadence.
    #[inline]
    pub const fn decode_backpressure_active(&self) -> bool {
        self.decode_fps_divisor > 1
    }

    /// Returns current congestion detector state.
    #[inline]
    pub const fn state(&self) -> BandwidthState {
        self.state
    }

    /// Produces a feedback packet payload summarizing current receiver measurements.
    #[inline]
    pub fn build_feedback(&self, recv_ts_us: u64) -> CcFeedback {
        CcFeedback {
            recv_ts_us,
            queue_delay_us: self.smoothed_queue_us,
            delay_gradient: self.trendline_slope,
            delivery_rate_bps: self.delivery_rate_bps,
            loss_rate: self.loss_tracker.estimated_loss_rate(),
            recent_max_burst: self.loss_tracker.recent_max_burst(),
        }
    }

    /// Returns a complete read-only snapshot of controller state.
    #[inline]
    pub fn snapshot(&self) -> CcSnapshot {
        CcSnapshot {
            target_bitrate_bps: self.target_bitrate_bps,
            suggested_qp_delta: self.suggested_qp_delta,
            state: self.state,
            target_queue_us: self.target_queue_us,
            smoothed_queue_us: self.smoothed_queue_us,
            kalman_gradient_us: self.kalman_gradient_us,
            trendline_slope: self.trendline_slope,
            delivery_rate_bps: self.delivery_rate_bps,
            loss_rate: self.loss_tracker.estimated_loss_rate(),
            mean_burst_len: self.loss_tracker.estimated_mean_burst(),
            decode_queue_depth: self.decode_queue_depth,
            decode_fps_divisor: self.decode_fps_divisor,
        }
    }
}

/// Scheduled transmit timestamp returned by [`SlicePacer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacingDecision {
    /// Absolute timestamp (microseconds) at which the packet should be sent.
    pub send_at_us: u64,
    /// Additional wait relative to `now_us` (`send_at_us - now_us`).
    pub delay_us: u64,
}

/// Microsecond-precision packet pacer (GCRA / EDT) that smooths bursts across
/// slice intervals while honoring a configurable `max_burst_bytes` allowance.
///
/// Tracks fractional nanoseconds internally so high bitrates (1 Gbps+) pace
/// without integer truncation drift. Zero heap allocations.
#[derive(Debug, Clone, Copy)]
pub struct SlicePacer {
    pacing_rate_bps: u64,
    slice_interval_us: u32,
    max_burst_bytes: u32,
    next_tx_ns: u128,
}

impl SlicePacer {
    /// Creates a new pacer with target rate `pacing_rate_bps`, slice period `slice_interval_us`,
    /// and burst allowance `max_burst_bytes`.
    pub fn new(pacing_rate_bps: u64, slice_interval_us: u32, max_burst_bytes: u32) -> Self {
        Self {
            pacing_rate_bps: pacing_rate_bps.max(100_000),
            slice_interval_us: slice_interval_us.max(100),
            max_burst_bytes,
            next_tx_ns: 0,
        }
    }

    /// Updates pacing rate (typically `1.10 * cc.target_bitrate_bps()` for clean drain headroom).
    #[inline]
    pub fn set_pacing_rate_bps(&mut self, rate_bps: u64) {
        self.pacing_rate_bps = rate_bps.max(100_000);
    }

    /// Returns the configured pacing rate in bits per second.
    #[inline]
    pub const fn pacing_rate_bps(&self) -> u64 {
        self.pacing_rate_bps
    }

    /// Updates the slice interval (microseconds) across which slice bursts are spread.
    #[inline]
    pub fn set_slice_interval_us(&mut self, interval_us: u32) {
        self.slice_interval_us = interval_us.max(100);
    }

    /// Resets pacing horizon (e.g. after an idle period).
    #[inline]
    pub fn reset(&mut self, now_us: u64) {
        self.next_tx_ns = u128::from(now_us) * 1_000;
    }

    /// Schedules a single packet of `packet_bytes`, honoring `max_burst_bytes` via
    /// GCRA earliest-departure-time pacing and returning its exact microsecond send time.
    #[inline]
    pub fn schedule_packet(&mut self, now_us: u64, packet_bytes: usize) -> PacingDecision {
        let now_ns = u128::from(now_us) * 1_000;
        let tat_ns = self.next_tx_ns.max(now_ns);

        let burst_allowance_ns = (u128::from(self.max_burst_bytes) * 8_000_000_000u128)
            / u128::from(self.pacing_rate_bps);
        let tx_ns = tat_ns.saturating_sub(burst_allowance_ns).max(now_ns);

        // Exact serialization duration in nanoseconds: bytes * 8 * 1e9 / rate_bps.
        let dur_ns = (packet_bytes as u128 * 8_000_000_000u128) / u128::from(self.pacing_rate_bps);
        self.next_tx_ns = tat_ns.saturating_add(dur_ns.max(1));

        let send_at_us = (tx_ns / 1_000) as u64;
        PacingDecision {
            send_at_us,
            delay_us: send_at_us.saturating_sub(now_us),
        }
    }

    /// Spreads `packet_count` packets of a slice evenly across `slice_interval_us`
    /// (never exceeding `pacing_rate_bps`) into caller-provided `out_send_times_us`.
    ///
    /// Returns the number of timestamps written (`min(packet_count, out_send_times_us.len())`).
    /// Performs **zero heap allocations**.
    pub fn schedule_slice_burst(
        &mut self,
        now_us: u64,
        packet_count: usize,
        avg_packet_bytes: usize,
        out_send_times_us: &mut [u64],
    ) -> usize {
        let count = packet_count.min(out_send_times_us.len());
        if count == 0 {
            return 0;
        }

        let now_ns = u128::from(now_us) * 1_000;
        let start_ns = self.next_tx_ns.max(now_ns);

        let per_pkt_rate_ns =
            (avg_packet_bytes as u128 * 8_000_000_000u128) / u128::from(self.pacing_rate_bps);
        // Spread across 85% of the slice interval so the final packet arrives ahead of the next slice.
        let slice_budget_ns = u128::from(self.slice_interval_us) * 850u128;
        let per_pkt_slice_ns = slice_budget_ns / (count as u128);
        let spacing_ns = per_pkt_rate_ns.max(per_pkt_slice_ns).max(1);

        let mut cursor_ns = start_ns;
        for slot in out_send_times_us.iter_mut().take(count) {
            *slot = (cursor_ns / 1_000) as u64;
            cursor_ns = cursor_ns.saturating_add(spacing_ns);
        }
        self.next_tx_ns = cursor_ns;
        count
    }
}
