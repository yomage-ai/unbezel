//! Deterministic Chaos Network Simulator (`xorshift64*`).
//!
//! Injects reproducible random packet loss, Gilbert-Elliott 2-state burst loss,
//! packet reordering, microsecond jitter, bottleneck serialization queueing,
//! and mid-stream bandwidth step-downs (e.g. `1 Gbps -> 20 Mbps`).

use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
};

/// Fast, deterministic `xorshift64*` PRNG (Vigna 2014).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XorShift64Star {
    state: u64,
}

impl XorShift64Star {
    /// Creates a new generator from `seed` (mapping `0` to a fixed non-zero constant).
    #[inline]
    pub const fn new(seed: u64) -> Self {
        let s = if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        };
        Self { state: s }
    }

    /// Returns the next 64-bit pseudorandom unsigned integer.
    #[inline]
    pub const fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Returns a uniform `f64` in `[0.0, 1.0)`.
    #[inline]
    pub fn next_f64(&mut self) -> f64 {
        // Use the top 53 bits for full IEEE-754 mantissa precision.
        let bits = self.next_u64() >> 11;
        (bits as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    /// Returns `true` with probability `prob` (`0.0..=1.0`).
    #[inline]
    pub fn chance(&mut self, prob: f64) -> bool {
        if prob <= 0.0 {
            return false;
        }
        if prob >= 1.0 {
            return true;
        }
        self.next_f64() < prob
    }

    /// Returns a uniform integer in `0..upper` (or `0` if `upper == 0`).
    #[inline]
    pub fn next_bound(&mut self, upper: u64) -> u64 {
        if upper <= 1 {
            return 0;
        }
        self.next_u64() % upper
    }
}

/// Scheduled mid-stream link bandwidth transition (e.g. `1 Gbps -> 20 Mbps`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BandwidthStep {
    /// Simulation timestamp (microseconds) at which the new bandwidth takes effect.
    pub at_ts_us: u64,
    /// New link bandwidth in bits per second.
    pub bandwidth_bps: u64,
}

/// Configuration parameters for [`ChaosNetwork`].
#[derive(Debug, Clone, PartialEq)]
pub struct ChaosConfig {
    /// Deterministic PRNG seed.
    pub seed: u64,
    /// Base one-way propagation delay in microseconds (excluding queueing & jitter).
    pub base_one_way_delay_us: u64,
    /// Initial link bottleneck bandwidth in bits per second (`0` = unlimited).
    pub bandwidth_bps: u64,
    /// Maximum bottleneck queue capacity in bytes (`0` = unlimited tail-drop buffer).
    pub max_queue_bytes: usize,
    /// Independent random packet loss probability (`0.0..=1.0`).
    pub random_loss_rate: f64,
    /// Gilbert-Elliott transition probability `P(Good -> Bad)`.
    pub gilbert_p_good_to_bad: f64,
    /// Gilbert-Elliott transition probability `P(Bad -> Good)` (`1 / mean_burst_len`).
    pub gilbert_p_bad_to_good: f64,
    /// Packet loss probability while in the Gilbert-Elliott `Bad` state (`0.0..=1.0`).
    pub gilbert_bad_loss_rate: f64,
    /// Maximum random microsecond jitter added per packet (`[0, jitter_us]`).
    pub jitter_us: u64,
    /// Probability that a surviving packet experiences additional reordering delay.
    pub reorder_prob: f64,
    /// Maximum extra delay (microseconds) applied to reordered packets.
    pub reorder_max_delay_us: u64,
    /// Optional scheduled bandwidth transitions (sorted automatically by `at_ts_us`).
    pub bandwidth_steps: Vec<BandwidthStep>,
}

impl Default for ChaosConfig {
    fn default() -> Self {
        Self {
            seed: 0x5553_505F_4348_414F,
            base_one_way_delay_us: 2_000,
            bandwidth_bps: 1_000_000_000,
            max_queue_bytes: 0,
            random_loss_rate: 0.0,
            gilbert_p_good_to_bad: 0.0,
            gilbert_p_bad_to_good: 1.0,
            gilbert_bad_loss_rate: 0.0,
            jitter_us: 0,
            reorder_prob: 0.0,
            reorder_max_delay_us: 0,
            bandwidth_steps: Vec::new(),
        }
    }
}

/// Reason a packet was dropped by [`ChaosNetwork`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// Dropped by independent random loss.
    RandomLoss,
    /// Dropped while in the Gilbert-Elliott `Bad` burst state.
    BurstLoss,
    /// Dropped because bottleneck queue exceeded `max_queue_bytes`.
    QueueOverflow,
}

/// Result of submitting a packet to [`ChaosNetwork::send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// Packet survived and is scheduled to arrive at `arrival_ts_us`.
    Scheduled {
        arrival_ts_us: u64,
        queue_delay_us: u64,
    },
    /// Packet was dropped by the simulated channel.
    Dropped(DropReason),
}

/// A packet delivered from [`ChaosNetwork`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveredPacket<T> {
    /// Original sender timestamp (microseconds).
    pub send_ts_us: u64,
    /// Simulated receiver arrival timestamp (microseconds).
    pub arrival_ts_us: u64,
    /// Bottleneck queueing delay experienced by this packet (microseconds).
    pub queue_delay_us: u64,
    /// Wire size of the packet in bytes.
    pub size_bytes: usize,
    /// Caller payload.
    pub payload: T,
}

/// Cumulative network impairment statistics recorded by [`ChaosNetwork`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChaosStats {
    /// Total packets submitted via `send`.
    pub packets_sent: u64,
    /// Total packets delivered (popped/drained).
    pub packets_delivered: u64,
    /// Packets dropped due to independent random loss.
    pub dropped_random: u64,
    /// Packets dropped due to Gilbert-Elliott burst state.
    pub dropped_burst: u64,
    /// Packets dropped due to bottleneck queue overflow.
    pub dropped_queue_overflow: u64,
    /// Surviving packets that arrived out of send order.
    pub packets_reordered: u64,
    /// Peak bottleneck queueing delay observed (microseconds).
    pub max_queue_delay_us: u64,
    /// Active bottleneck bandwidth (bits per second).
    pub current_bandwidth_bps: u64,
}

#[derive(Debug)]
struct InFlight<T> {
    arrival_ts_us: u64,
    insert_seq: u64,
    send_ts_us: u64,
    queue_delay_us: u64,
    size_bytes: usize,
    payload: T,
}

impl<T> PartialEq for InFlight<T> {
    fn eq(&self, other: &Self) -> bool {
        self.arrival_ts_us == other.arrival_ts_us && self.insert_seq == other.insert_seq
    }
}

impl<T> Eq for InFlight<T> {}

impl<T> PartialOrd for InFlight<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for InFlight<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.arrival_ts_us
            .cmp(&other.arrival_ts_us)
            .then_with(|| self.insert_seq.cmp(&other.insert_seq))
    }
}

/// Deterministic discrete-event network channel simulator.
#[derive(Debug)]
pub struct ChaosNetwork<T> {
    config: ChaosConfig,
    rng: XorShift64Star,
    in_bad_state: bool,
    current_bw_bps: u64,
    next_step_idx: usize,
    link_free_ts_us: u64,
    insert_seq: u64,
    highest_delivered_seq: u64,
    in_flight: BinaryHeap<Reverse<InFlight<T>>>,
    stats: ChaosStats,
}

impl<T> ChaosNetwork<T> {
    /// Creates a new deterministic chaos network from `config`.
    pub fn new(mut config: ChaosConfig) -> Self {
        config.bandwidth_steps.sort_by_key(|s| s.at_ts_us);
        let bw = config.bandwidth_bps;
        let rng = XorShift64Star::new(config.seed);
        Self {
            config,
            rng,
            in_bad_state: false,
            current_bw_bps: bw,
            next_step_idx: 0,
            link_free_ts_us: 0,
            insert_seq: 0,
            highest_delivered_seq: 0,
            in_flight: BinaryHeap::new(),
            stats: ChaosStats {
                current_bandwidth_bps: bw,
                ..ChaosStats::default()
            },
        }
    }

    /// Returns cumulative network impairment statistics.
    #[inline]
    pub const fn stats(&self) -> &ChaosStats {
        &self.stats
    }

    /// Returns the number of surviving packets currently in flight.
    #[inline]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Returns the currently active bottleneck link bandwidth (bits per second).
    #[inline]
    pub const fn current_bandwidth_bps(&self) -> u64 {
        self.current_bw_bps
    }

    /// Manually overrides bottleneck bandwidth mid-simulation.
    #[inline]
    pub fn set_bandwidth_bps(&mut self, bandwidth_bps: u64) {
        self.current_bw_bps = bandwidth_bps;
        self.stats.current_bandwidth_bps = bandwidth_bps;
    }

    /// Forces the Gilbert-Elliott channel state directly (useful for targeted burst tests).
    #[inline]
    pub fn set_burst_state(&mut self, in_bad_state: bool) {
        self.in_bad_state = in_bad_state;
    }

    /// Returns the earliest arrival timestamp among currently in-flight packets.
    #[inline]
    pub fn next_arrival_ts_us(&self) -> Option<u64> {
        self.in_flight.peek().map(|Reverse(p)| p.arrival_ts_us)
    }

    /// Submits a packet at `send_ts_us` with wire size `size_bytes`.
    pub fn send(&mut self, send_ts_us: u64, size_bytes: usize, payload: T) -> SendOutcome {
        self.apply_bandwidth_steps(send_ts_us);
        self.stats.packets_sent += 1;

        // 1. Bottleneck serialization queue & optional tail-drop buffer.
        let queue_start_us = send_ts_us.max(self.link_free_ts_us);
        let queue_delay_us = queue_start_us.saturating_sub(send_ts_us);

        let serialization_us = if self.current_bw_bps == 0 {
            0
        } else {
            let bits = (size_bytes as u128).saturating_mul(8_000_000);
            let dur = bits / u128::from(self.current_bw_bps);
            dur.max(1) as u64
        };

        if self.config.max_queue_bytes > 0 && self.current_bw_bps > 0 {
            let queued_bytes = ((u128::from(queue_delay_us) * u128::from(self.current_bw_bps))
                / 8_000_000) as usize;
            if queued_bytes.saturating_add(size_bytes) > self.config.max_queue_bytes {
                self.stats.dropped_queue_overflow += 1;
                return SendOutcome::Dropped(DropReason::QueueOverflow);
            }
        }

        // 2. Advance Gilbert-Elliott 2-state burst Markov chain.
        if self.in_bad_state {
            if self.rng.chance(self.config.gilbert_p_bad_to_good) {
                self.in_bad_state = false;
            }
        } else if self.rng.chance(self.config.gilbert_p_good_to_bad) {
            self.in_bad_state = true;
        }

        // Advance bottleneck link departure time for packets entering the link.
        self.link_free_ts_us = queue_start_us.saturating_add(serialization_us);
        if queue_delay_us > self.stats.max_queue_delay_us {
            self.stats.max_queue_delay_us = queue_delay_us;
        }

        // 3. Apply burst loss and independent random loss.
        if self.in_bad_state && self.rng.chance(self.config.gilbert_bad_loss_rate) {
            self.stats.dropped_burst += 1;
            return SendOutcome::Dropped(DropReason::BurstLoss);
        }
        if self.rng.chance(self.config.random_loss_rate) {
            self.stats.dropped_random += 1;
            return SendOutcome::Dropped(DropReason::RandomLoss);
        }

        // 4. Compute arrival timestamp with propagation delay + jitter + optional reordering.
        let jitter = self.rng.next_bound(self.config.jitter_us.saturating_add(1));
        let reorder_extra = if self.rng.chance(self.config.reorder_prob) {
            self.rng
                .next_bound(self.config.reorder_max_delay_us.saturating_add(1))
        } else {
            0
        };

        let arrival_ts_us = queue_start_us
            .saturating_add(serialization_us)
            .saturating_add(self.config.base_one_way_delay_us)
            .saturating_add(jitter)
            .saturating_add(reorder_extra);

        self.insert_seq += 1;
        self.in_flight.push(Reverse(InFlight {
            arrival_ts_us,
            insert_seq: self.insert_seq,
            send_ts_us,
            queue_delay_us,
            size_bytes,
            payload,
        }));

        SendOutcome::Scheduled {
            arrival_ts_us,
            queue_delay_us,
        }
    }

    /// Pops the next packet whose `arrival_ts_us <= now_us`.
    pub fn pop_ready(&mut self, now_us: u64) -> Option<DeliveredPacket<T>> {
        if let Some(Reverse(top)) = self.in_flight.peek()
            && top.arrival_ts_us > now_us
        {
            return None;
        }
        self.pop_next()
    }

    /// Pops the earliest in-flight packet regardless of `now_us`.
    pub fn pop_next(&mut self) -> Option<DeliveredPacket<T>> {
        let Reverse(pkt) = self.in_flight.pop()?;
        self.stats.packets_delivered += 1;
        if pkt.insert_seq < self.highest_delivered_seq {
            self.stats.packets_reordered += 1;
        } else {
            self.highest_delivered_seq = pkt.insert_seq;
        }
        Some(DeliveredPacket {
            send_ts_us: pkt.send_ts_us,
            arrival_ts_us: pkt.arrival_ts_us,
            queue_delay_us: pkt.queue_delay_us,
            size_bytes: pkt.size_bytes,
            payload: pkt.payload,
        })
    }

    /// Drains all packets with `arrival_ts_us <= now_us` into `out` in arrival order.
    pub fn drain_ready_into(&mut self, now_us: u64, out: &mut Vec<DeliveredPacket<T>>) -> usize {
        let mut count = 0;
        while let Some(pkt) = self.pop_ready(now_us) {
            out.push(pkt);
            count += 1;
        }
        count
    }

    #[inline]
    fn apply_bandwidth_steps(&mut self, now_us: u64) {
        while self.next_step_idx < self.config.bandwidth_steps.len() {
            let step = self.config.bandwidth_steps[self.next_step_idx];
            if now_us >= step.at_ts_us {
                self.current_bw_bps = step.bandwidth_bps;
                self.stats.current_bandwidth_bps = step.bandwidth_bps;
                self.next_step_idx += 1;
            } else {
                break;
            }
        }
    }
}
