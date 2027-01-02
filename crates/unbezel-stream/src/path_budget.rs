//! Judges the path from the sender's own packets and budgets paced WAN media.
//!
//! [`DeliveryMeter`] times one set of packets twice, on departure and on
//! acknowledgement, and [`WanMediaBudget`] limits the encoder only when those
//! two spans show that the path cannot keep up.

use unbezel_stream_core::BandwidthState;
use unbezel_stream_proto::FeedbackAck;

const WINDOW_US: u64 = 200_000;
/// A gap this long means the source paused. It says nothing about the path.
const STALE_US: u64 = 1_000_000;
/// Feedback is polled once per capture, so arrival times are quantized to about
/// a frame. Smaller growth than this is indistinguishable from that.
const MIN_GROWTH_US: u64 = 60_000;
/// A policer drops instead of queueing. Ordinary WAN loss belongs to FEC and
/// must not lower the rate, because sending less does not reduce it.
const POLICED_LOSS_PCT: u64 = 30;
const MIN_LOSS_SAMPLE: u64 = 20;
/// Packets still waiting somewhere on the path. Their ACKs describe an older
/// rate, so the limit must not rise on them.
const DRAINED_US: u64 = 50_000;
/// A full bottleneck queue no longer grows, but it is still our traffic.
const STANDING_US: u64 = 150_000;
/// The round-trip baseline is the minimum of this epoch and the one before.
const BASELINE_US: u64 = 10_000_000;
/// About 2.5 s at the 32 Mbps WAN ceiling, well beyond any usable RTT.
const SLOTS: usize = 8192;

#[derive(Clone, Copy, Default)]
struct Slot {
    seq: u16,
    valid: bool,
    queued_us: u64,
    /// Wire bytes sent up to and including this packet.
    sent: u64,
}

#[derive(Clone, Copy)]
struct Mark {
    sent: u64,
    departed_us: u64,
    acked_us: u64,
    lost: u64,
    received: u64,
}

/// What one window of acknowledged packets says about the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PathSample {
    pub(crate) delivered_bps: u64,
    /// These packets took clearly longer to arrive than to leave.
    pub(crate) overfed: bool,
    /// Shortest round trip in the window, above the path's baseline.
    pub(crate) queue_us: u64,
}

/// Measures delivery from the sender's own packets. Receiver-reported rates
/// count payload only, are smoothed with a downward bias and describe traffic
/// from one RTT ago, so comparing them with bytes sent just now reports
/// congestion on an idle path.
pub(crate) struct DeliveryMeter {
    slots: Box<[Slot]>,
    sent: u64,
    anchor: Option<Mark>,
    newest: u64,
    window_rtt: u64,
    epoch_us: u64,
    epoch_rtt: [u64; 2],
}

impl Default for DeliveryMeter {
    fn default() -> Self {
        Self {
            slots: vec![Slot::default(); SLOTS].into_boxed_slice(),
            sent: 0,
            anchor: None,
            newest: 0,
            window_rtt: u64::MAX,
            epoch_us: 0,
            epoch_rtt: [u64::MAX; 2],
        }
    }
}

impl DeliveryMeter {
    pub(crate) fn record(&mut self, start_seq: u16, packets: usize, wire_bytes: usize, now: u64) {
        let packets = packets.min(SLOTS);
        for n in 1..=packets {
            let seq = start_seq.wrapping_add((n - 1) as u16);
            self.slots[usize::from(seq) % SLOTS] = Slot {
                seq,
                valid: true,
                queued_us: now,
                sent: self.sent + (wire_bytes * n / packets) as u64,
            };
        }
        self.sent += wire_bytes as u64;
    }

    /// `lost` and `received` are the lifetime totals of the SACK loss tracker.
    /// `tx_wait` returns how long the local pacer held a packet back.
    pub(crate) fn on_ack(
        &mut self,
        ack: &FeedbackAck,
        now: u64,
        (lost, received): (u64, u64),
        tx_wait: impl Fn(u16) -> Option<u32>,
    ) -> Option<PathSample> {
        // Audio, cursor and control packets share the sequence space without
        // being recorded, so the newest media packet can sit just behind.
        let slot = (0..=64).find_map(|back| {
            let seq = ack.highest_packet_seq.wrapping_sub(back);
            let slot = self.slots[usize::from(seq) % SLOTS];
            (slot.valid && slot.seq == seq && ack.is_acked(seq)).then_some(slot)
        })?;
        // Heartbeats repeat the last ACK. Only its first copy has a timing.
        if slot.sent <= self.newest {
            return None;
        }
        self.newest = slot.sent;
        let mark = Mark {
            sent: slot.sent,
            departed_us: slot.queued_us + u64::from(tx_wait(slot.seq).unwrap_or(0)),
            acked_us: now,
            lost,
            received,
        };
        let rtt = now.saturating_sub(mark.departed_us);
        if now.saturating_sub(self.epoch_us) >= BASELINE_US {
            self.epoch_us = now;
            self.epoch_rtt = [u64::MAX, self.epoch_rtt[0]];
        }
        self.epoch_rtt[0] = self.epoch_rtt[0].min(rtt);
        self.window_rtt = self.window_rtt.min(rtt);
        let Some(from) = self.anchor else {
            self.anchor = Some(mark);
            return None;
        };
        let arrival = now.saturating_sub(from.acked_us);
        let departure = mark.departed_us.saturating_sub(from.departed_us);
        // Close on departure time. On a slow path a window closed on arrival
        // covers fewer packets, and the growth cancels out.
        if departure < WINDOW_US && arrival < 2 * WINDOW_US {
            return None;
        }
        self.anchor = Some(mark);
        let baseline = self.epoch_rtt[0].min(self.epoch_rtt[1]);
        let queue_us = std::mem::replace(&mut self.window_rtt, u64::MAX) - baseline;
        let lost = lost.saturating_sub(from.lost);
        let total = lost + received.saturating_sub(from.received);
        let bytes = mark.sent - from.sent;
        let arrived = bytes - (bytes * lost).checked_div(total).unwrap_or(0);
        let growth = arrival.saturating_sub(departure.max(WINDOW_US));
        let policed = total >= MIN_LOSS_SAMPLE && lost * 100 >= total * POLICED_LOSS_PCT;
        Some(PathSample {
            delivered_bps: arrived * 8_000_000 / arrival.max(departure),
            overfed: arrival < STALE_US
                && (policed || growth >= MIN_GROWTH_US.max(departure.max(WINDOW_US) / 4)),
            queue_us,
        })
    }
}

/// A local link queues far less than a WAN path before it is overloaded.
const LAN_STANDING_US: u64 = 30_000;
/// Enough waiting to stop raising the rate of a link that is already busy.
const LAN_FILLING_US: u64 = 10_000;

/// Judges an unpaced local link. One-way delay cannot: it includes the time a busy viewer takes
/// to read its socket, which reaches tens of milliseconds on a path that loses nothing.
#[derive(Default)]
pub(crate) struct LanPathJudge {
    slowed: bool,
}

impl LanPathJudge {
    /// `initial` is the rate a new session may use without having tested the path.
    pub(crate) fn judge(&mut self, path: PathSample, target: u64, initial: u64) -> BandwidthState {
        let PathSample {
            delivered_bps,
            overfed,
            queue_us,
        } = path;
        // Light traffic did not fill the queue, and cutting it would not help.
        let light = delivered_bps < target / 2;
        // Even the luckiest packet of the window waited, so this is not a viewer that stood
        // still for a moment. A single slow window can be.
        let standing = queue_us >= LAN_STANDING_US;
        let slow = std::mem::replace(&mut self.slowed, overfed) && overfed;
        let filled = delivered_bps >= target / 10 * 9;
        if delivered_bps < target && (slow || (standing && !light)) {
            BandwidthState::Overusing
        } else if overfed || standing {
            BandwidthState::Normal
        } else if (filled && queue_us < LAN_FILLING_US) || (light && target < initial) {
            BandwidthState::Underusing
        } else {
            BandwidthState::Normal
        }
    }
}

/// A local pacer can hide a bottleneck from delay-based CC. Limit source
/// production only after repeated pressure in fresh delivery samples. Leave
/// the transport rate unchanged so queued data drains and probes can recover.
#[derive(Default)]
pub(crate) struct WanMediaBudget {
    last_us: Option<u64>,
    congested: bool,
    peak_queued: usize,
    limit: Option<u64>,
    initial_probe: u64,
    video_probe: Option<u64>,
}

impl WanMediaBudget {
    /// Starts video at `initial` and raises it on demonstrated throughput.
    pub(crate) fn probing_from(initial: u64) -> Self {
        Self {
            initial_probe: initial,
            video_probe: Some(initial),
            ..Self::default()
        }
    }

    // Polling feedback immediately after enqueue sees our own fresh burst.
    // Only packets still present at the next capture indicate a backlog.
    pub(crate) fn begin_capture(&mut self, queued: usize) {
        self.peak_queued = self.peak_queued.max(queued);
    }

    pub(crate) fn observe(&mut self, now: u64, path: PathSample, target: u64, floor: u64) {
        let delivered = path.delivered_bps;
        let elapsed = self
            .last_us
            .map_or(u64::MAX, |last| now.saturating_sub(last));
        if elapsed < WINDOW_US / 2 || delivered == 0 {
            return;
        }
        self.last_us = Some(now);
        let queued = std::mem::take(&mut self.peak_queued);
        // Judge this window against what video was allowed to send in it,
        // before the limit below changes for the next one.
        let allowed = self.video_target(target);
        let filled = delivered >= allowed * 3 / 4;
        // A longer route also raises the round trip. Light traffic did not
        // cause that and must not be cut for it.
        let standing = path.queue_us >= STANDING_US && delivered >= allowed / 2;
        let pressure = (path.overfed || standing || (queued >= 12 && delivered >= floor))
            && delivered < target * 3 / 4;
        let drained = path.queue_us < DRAINED_US;
        if pressure && self.congested && elapsed < STALE_US {
            // One delivery sample can straddle a scene cut or IDR burst.
            // A large downward step fills the hardware encoder's leaky
            // bucket for many frames. Bound each *local* cut to 20% per
            // window. A lower network CC target still applies immediately.
            let step = allowed * 4 / 5;
            self.limit = Some((delivered * 9 / 10).max(step).max(floor));
        } else if !pressure && let Some(limit) = self.limit {
            let next = limit + (limit / 16).max(200_000);
            if elapsed >= STALE_US {
                // The source paused, so the limit has no evidence left. Start
                // over like a new session, not at the last peak.
                let restart = limit.max(self.initial_probe);
                self.video_probe = self.video_probe.map(|probe| probe.min(restart));
                self.limit = None;
            } else if drained {
                self.limit = (next < target).then_some(next);
            }
        }
        // A text-only interval can leave the CC target far above the last
        // *tested* throughput. Don't spend that entire headroom on the first
        // full-motion burst. Probe progressively when video fills the link,
        // without limiting the pacer, lossless tiles or low-rate recovery.
        // The limit is temporary and never lowers the probe itself: desktop
        // traffic cannot fill the link, so a lowered probe would never recover.
        if let Some(probe) = self.video_probe
            && filled
            && !pressure
            && drained
            && allowed == probe
        {
            self.video_probe = Some((probe + (probe / 16).max(200_000)).min(target));
        }
        self.congested = pressure;
    }

    pub(crate) fn video_target(&self, target: u64) -> u64 {
        self.apply(self.video_probe.unwrap_or(target).min(target))
    }

    pub(crate) fn apply(&self, target: u64) -> u64 {
        self.limit.map_or(target, |limit| target.min(limit))
    }

    // The QUIC receive rate includes lossless updates and FEC. Spending
    // the entire probed wire rate again on H.26x bursts starves those
    // packets on mixed desktop/video transitions. Apply the reservation
    // only to the probe, never compound it with a lower CC/local cap.
    pub(crate) fn hybrid_quic_video_target(&self, target: u64, overhead: f64) -> u64 {
        let probe = self.video_probe.map_or(target, |rate| {
            (rate as f64 / (1.0 + overhead.clamp(0.0, 1.0))) as u64
        });
        self.apply(probe.min(target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use unbezel_stream_core::{UspCc, UspCcConfig};

    const TARGET: u64 = 32_000_000;
    const FLOOR: u64 = 2_000_000;
    const PACKET: usize = 1_200;

    const fn steady(delivered_bps: u64) -> PathSample {
        PathSample {
            delivered_bps,
            overfed: false,
            queue_us: 0,
        }
    }

    const fn overfed(delivered_bps: u64) -> PathSample {
        PathSample {
            delivered_bps,
            overfed: true,
            queue_us: STANDING_US,
        }
    }

    /// A paced sender, a path and periodic ACKs, all in virtual time.
    struct Link {
        meter: DeliveryMeter,
        budget: WanMediaBudget,
        now: u64,
        seq: u16,
        rng: u64,
        pacer_free: u64,
        bottleneck_free: u64,
        flight: VecDeque<(u64, u16)>,
        acks: VecDeque<(u64, u16)>,
        newest: Option<u16>,
        received: u64,
        lost: u64,
        lowest: u64,
        waits: Vec<u32>,
    }

    impl Link {
        fn new() -> Self {
            Self {
                meter: DeliveryMeter::default(),
                budget: WanMediaBudget::probing_from(8_000_000),
                now: 1_000_000,
                seq: u16::MAX - 500,
                rng: 0x9E37_79B9_7F4A_7C15,
                pacer_free: 0,
                bottleneck_free: 0,
                flight: VecDeque::new(),
                acks: VecDeque::new(),
                newest: None,
                received: 0,
                lost: 0,
                lowest: u64::MAX,
                waits: vec![0; 65_536],
            }
        }

        fn random(&mut self, below: u64) -> u64 {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            self.rng % below
        }

        /// Sends `frame(video_target)` bytes every 33 ms for `secs`.
        fn run(
            &mut self,
            secs: u64,
            rtt_ms: u64,
            capacity: Option<u64>,
            loss_pct: u64,
            frame: impl Fn(u64, u64) -> usize,
        ) -> u64 {
            let start = self.now;
            let (mut next_frame, mut next_ack) = (start, start);
            while self.now < start + secs * 1_000_000 {
                if self.now >= next_frame {
                    next_frame += 33_000;
                    let bytes = frame(self.now - start, self.budget.video_target(TARGET));
                    let packets = bytes.div_ceil(PACKET);
                    self.budget.begin_capture(0);
                    self.meter
                        .record(self.seq, packets, packets * PACKET, self.now);
                    for _ in 0..packets {
                        // 40 Mbps pacer, then an optional bottleneck queue.
                        self.pacer_free = self.pacer_free.max(self.now) + 240;
                        self.waits[usize::from(self.seq)] = (self.pacer_free - self.now) as u32;
                        let mut at = self.pacer_free;
                        let mut dropped = false;
                        if let Some(bps) = capacity {
                            // Drop-tail queue holding 300 ms.
                            dropped = self.bottleneck_free > at + 300_000;
                            if !dropped {
                                self.bottleneck_free =
                                    self.bottleneck_free.max(at) + PACKET as u64 * 8_000_000 / bps;
                            }
                            at = self.bottleneck_free;
                        }
                        at += rtt_ms * 500 + self.random(3_000);
                        if let Some(&(last, _)) = self.flight.back() {
                            at = at.max(last);
                        }
                        if self.random(100) < loss_pct || dropped {
                            self.lost += 1;
                        } else {
                            self.flight.push_back((at, self.seq));
                        }
                        self.seq = self.seq.wrapping_add(1);
                    }
                }
                while self.flight.front().is_some_and(|p| p.0 <= self.now) {
                    self.newest = self.flight.pop_front().map(|p| p.1);
                    self.received += 1;
                }
                if self.now >= next_ack
                    && let Some(seq) = self.newest
                {
                    next_ack = self.now + 5_000;
                    self.acks.push_back((self.now + rtt_ms * 500, seq));
                }
                while self.acks.front().is_some_and(|a| a.0 <= self.now) {
                    let (_, highest_packet_seq) = self.acks.pop_front().unwrap();
                    let ack = FeedbackAck {
                        highest_packet_seq,
                        ..FeedbackAck::default()
                    };
                    let waits = &self.waits;
                    if let Some(sample) =
                        self.meter
                            .on_ack(&ack, self.now, (self.lost, self.received), |seq| {
                                Some(waits[usize::from(seq)])
                            })
                    {
                        self.budget.observe(self.now, sample, TARGET, FLOOR);
                    }
                    self.lowest = self.lowest.min(self.budget.video_target(TARGET));
                }
                self.now += 500;
            }
            self.budget.video_target(TARGET)
        }
    }

    fn settle(_: u64, _: u64) -> usize {
        16_400
    }

    fn video(_: u64, target: u64) -> usize {
        (target / 8 / 30) as usize
    }

    /// Scrolling for 0.7 s, sharpening for 1.7 s, then a still screen.
    fn desktop(at: u64, target: u64) -> usize {
        match at % 4_000_000 {
            0..700_000 => video(at, target),
            700_000..2_400_000 => 16_400,
            _ => 0,
        }
    }

    #[test]
    fn a_healthy_path_never_loses_bitrate_to_light_traffic() {
        for rtt in [12, 175] {
            for loss in [0, 5, 18] {
                for traffic in [settle, desktop, video] {
                    let mut link = Link::new();
                    link.run(20, rtt, None, loss, traffic);
                    assert!(
                        link.lowest >= 8_000_000,
                        "rtt={rtt} loss={loss} fell to {}",
                        link.lowest
                    );
                }
            }
        }
    }

    #[test]
    fn a_real_bottleneck_still_limits_video_and_recovery_needs_no_video() {
        for rtt in [12, 175] {
            let mut link = Link::new();
            let limited = link.run(20, rtt, Some(5_000_000), 0, video);
            assert!(
                (3_500_000..6_000_000).contains(&limited),
                "rtt={rtt} settled at {limited}"
            );
            // Only text follows. The bitrate must be back before the next
            // scroll, which is what the user would otherwise see as blur.
            let restored = link.run(8, rtt, None, 0, settle);
            assert!(restored >= 8_000_000, "rtt={rtt} stuck at {restored}");
        }
    }

    #[test]
    fn repeated_acks_and_source_pauses_are_not_congestion() {
        let mut meter = DeliveryMeter::default();
        let ack = |highest_packet_seq| FeedbackAck {
            highest_packet_seq,
            ..FeedbackAck::default()
        };
        meter.record(0, 1, 1_200, 1_000_000);
        assert_eq!(meter.on_ack(&ack(0), 1_100_000, (0, 1), |_| None), None);
        // A heartbeat three seconds later still carries sequence 0.
        assert_eq!(meter.on_ack(&ack(0), 4_100_000, (0, 1), |_| None), None);
        meter.record(1, 1, 1_200, 5_000_000);
        // Unrecorded audio packets follow the media packet.
        let mut later = ack(4);
        later.sack_bitmap = 0b111;
        let sample = meter.on_ack(&later, 5_100_000, (0, 2), |_| None).unwrap();
        assert!(!sample.overfed);
        // The packet itself must be acknowledged, not merely passed over.
        meter.record(5, 1, 1_200, 5_300_000);
        assert_eq!(meter.on_ack(&ack(6), 5_400_000, (1, 3), |_| None), None);
    }

    #[test]
    fn heavy_policing_is_pressure_even_without_queueing() {
        let mut link = Link::new();
        let limited = link.run(10, 50, None, 45, video);
        assert!(limited < 8_000_000, "{limited}");
    }

    #[test]
    fn sustained_overfeed_limits_media_even_with_empty_local_queue() {
        let mut budget = WanMediaBudget::default();
        let mut sample = |now, path| {
            budget.observe(now, path, TARGET, FLOOR);
            budget.apply(TARGET)
        };
        assert_eq!(sample(0, steady(4_000_000)), TARGET);
        // A short burst and a pause.
        assert_eq!(sample(200_000, overfed(4_000_000)), TARGET);
        assert_eq!(sample(400_000, steady(4_000_000)), TARGET);
        assert_eq!(sample(600_000, overfed(4_000_000)), TARGET);
        assert_eq!(sample(800_000, overfed(4_000_000)), 25_600_000);
        assert!(sample(1_000_000, overfed(4_000_000)) < 25_600_000);
        assert_eq!(sample(3_000_000, steady(4_000_000)), TARGET);
    }

    #[test]
    fn hybrid_quic_reserves_overhead_once_and_never_exceeds_cc() {
        let mut budget = WanMediaBudget::probing_from(13_500_000);
        assert_eq!(budget.hybrid_quic_video_target(TARGET, 0.35), 10_000_000);
        assert_eq!(budget.video_target(TARGET), 13_500_000);
        assert_eq!(budget.hybrid_quic_video_target(8_000_000, 0.35), 8_000_000);
        budget.limit = Some(5_000_000);
        assert_eq!(budget.hybrid_quic_video_target(TARGET, 0.35), 5_000_000);
    }

    #[test]
    fn wan_video_only_probes_on_demonstrated_throughput() {
        let mut budget = WanMediaBudget::probing_from(8_000_000);
        for n in 0..20 {
            budget.observe(n * 200_000, steady(1_500_000), TARGET, FLOOR);
        }
        assert_eq!(budget.video_target(TARGET), 8_000_000);
        assert_eq!(budget.apply(TARGET), TARGET);
        for n in 20..50 {
            budget.observe(n * 200_000, steady(TARGET), TARGET, FLOOR);
            if n == 20 {
                assert_eq!(budget.video_target(TARGET), 8_500_000);
            }
        }
        assert_eq!(budget.video_target(TARGET), TARGET);
        assert_eq!(budget.video_target(2_000_000), 2_000_000);
        assert_eq!(WanMediaBudget::default().video_target(TARGET), TARGET);
    }

    #[test]
    fn a_pause_after_congestion_restarts_from_the_initial_rate() {
        let mut budget = WanMediaBudget::probing_from(8_000_000);
        for n in 0..40 {
            budget.observe(n * 200_000, steady(TARGET), TARGET, FLOOR);
        }
        assert_eq!(budget.video_target(TARGET), TARGET);
        for n in 40..60 {
            budget.observe(n * 200_000, overfed(4_000_000), TARGET, FLOOR);
        }
        assert_eq!(budget.video_target(TARGET), 3_600_000);
        budget.observe(15_000_000, steady(1_000), TARGET, FLOOR);
        assert_eq!(budget.video_target(TARGET), 8_000_000);
    }

    #[test]
    fn wan_media_budget_requires_sustained_backlog_and_recovers() {
        let mut budget = WanMediaBudget::default();
        let sample = |budget: &mut WanMediaBudget, now, queue, rate| {
            budget.begin_capture(queue);
            budget.observe(now, steady(rate), TARGET, FLOOR);
            budget.apply(TARGET)
        };
        // A low delivery rate alone can mean an easy-to-compress scene.
        for n in 0..10 {
            budget.observe(n * 250_000, steady(4_000_000), TARGET, FLOOR);
            assert_eq!(budget.apply(TARGET), TARGET);
        }
        let mut budget = WanMediaBudget::default();
        assert_eq!(sample(&mut budget, 0, 30, 8_000_000), TARGET);
        assert_eq!(sample(&mut budget, 30_000, 30, 8_000_000), TARGET);
        assert_eq!(sample(&mut budget, 250_000, 30, 8_000_000), 25_600_000);
        assert_eq!(budget.apply(2_000_000), 2_000_000);
        for n in 2..=7 {
            sample(&mut budget, n * 250_000, 30, 8_000_000);
        }
        assert_eq!(budget.apply(TARGET), 7_200_000);
        assert!(sample(&mut budget, 2_000_000, 0, 8_000_000) > 7_200_000);
        assert_eq!(sample(&mut budget, 3_500_000, 0, 1_000), TARGET);
        assert_eq!(sample(&mut budget, 3_750_000, 20, 1_000), TARGET);
    }

    /// An unpaced sender on a local link, a viewer that reads its socket only between other
    /// work, and the real rate controller, all in virtual time.
    struct Lan {
        meter: DeliveryMeter,
        judge: LanPathJudge,
        cc: UspCc,
        now: u64,
        seq: u16,
        rng: u64,
        bottleneck_free: u64,
        viewer_busy_until: u64,
        flight: VecDeque<(u64, u16)>,
        received: u64,
        lost: u64,
        lowest: u64,
        longest_queue: u64,
    }

    const LAN_START: u64 = 24_000_000;

    impl Lan {
        fn new() -> Self {
            Self {
                meter: DeliveryMeter::default(),
                judge: LanPathJudge::default(),
                cc: UspCc::new(UspCcConfig {
                    initial_bitrate_bps: LAN_START,
                    ..UspCcConfig::default()
                }),
                now: 1_000_000,
                seq: u16::MAX - 500,
                rng: 0x9E37_79B9_7F4A_7C15,
                bottleneck_free: 0,
                viewer_busy_until: 0,
                flight: VecDeque::new(),
                received: 0,
                lost: 0,
                lowest: u64::MAX,
                longest_queue: 0,
            }
        }

        /// Sends `frame(target)` bytes per 60 Hz capture for `secs`. After each read the viewer
        /// is busy for up to `busy_us`.
        fn run(
            &mut self,
            secs: u64,
            capacity: u64,
            busy_us: u64,
            frame: impl Fn(u64, u64) -> usize,
        ) -> u64 {
            let end = self.now + secs * 1_000_000;
            let start = self.now;
            (self.lowest, self.longest_queue) = (u64::MAX, 0);
            let mut newest = None;
            let mut next_capture = self.now;
            while self.now < end {
                if self.now >= self.viewer_busy_until {
                    while self.flight.front().is_some_and(|p| p.0 <= self.now) {
                        newest = self.flight.pop_front().map(|p| p.1);
                        self.received += 1;
                    }
                    self.rng ^= self.rng << 13;
                    self.rng ^= self.rng >> 7;
                    self.rng ^= self.rng << 17;
                    self.viewer_busy_until = self.now + self.rng % busy_us.max(1);
                }
                // The sender reads feedback once per capture, then sends.
                if self.now >= next_capture {
                    next_capture += 16_667;
                    if let Some(highest_packet_seq) = newest {
                        let ack = FeedbackAck {
                            highest_packet_seq,
                            ..FeedbackAck::default()
                        };
                        let counts = (self.lost, self.received);
                        if let Some(path) = self.meter.on_ack(&ack, self.now, counts, |_| None) {
                            let target = self.cc.target_bitrate_bps();
                            let state = self.judge.judge(path, target, LAN_START);
                            self.cc.on_path_state(self.now, state, path.delivered_bps);
                        }
                    }
                    let target = self.cc.target_bitrate_bps();
                    self.lowest = self.lowest.min(target);
                    let packets = frame(self.now - start, target).div_ceil(PACKET);
                    self.meter
                        .record(self.seq, packets, packets * PACKET, self.now);
                    for _ in 0..packets {
                        // Drop-tail queue holding 300 ms.
                        if self.bottleneck_free > self.now + 300_000 {
                            self.lost += 1;
                        } else {
                            self.bottleneck_free = self.bottleneck_free.max(self.now)
                                + PACKET as u64 * 8_000_000 / capacity;
                            self.flight
                                .push_back((self.bottleneck_free + 250, self.seq));
                        }
                        self.seq = self.seq.wrapping_add(1);
                    }
                    let queue = self.bottleneck_free.saturating_sub(self.now);
                    self.longest_queue = self.longest_queue.max(queue);
                }
                self.now += 250;
            }
            self.cc.target_bitrate_bps()
        }
    }

    fn lan_video(_: u64, target: u64) -> usize {
        (target / 8 / 60) as usize
    }

    fn lan_typing(at: u64, _: u64) -> usize {
        if at % 200_000 < 17_000 { 3_000 } else { 0 }
    }

    #[test]
    fn a_busy_viewer_never_lowers_the_rate_on_a_fast_local_link() {
        for busy_us in [0, 5_000, 25_000, 45_000] {
            for traffic in [lan_typing, lan_video] {
                let mut link = Lan::new();
                link.run(20, 1_000_000_000, busy_us, traffic);
                assert!(
                    link.lowest >= LAN_START,
                    "busy={busy_us} fell to {}",
                    link.lowest
                );
            }
        }
    }

    #[test]
    fn a_weak_local_link_settles_near_its_capacity_and_recovers() {
        for busy_us in [0, 5_000, 25_000] {
            let mut link = Lan::new();
            link.run(3, 1_000_000_000, busy_us, lan_video);
            // The sudden drop itself fills the link's buffer. Judge what follows.
            link.run(6, 12_000_000, busy_us, lan_video);
            link.run(10, 12_000_000, busy_us, lan_video);
            assert!(
                (6_000_000..=16_000_000).contains(&link.lowest),
                "busy={busy_us} fell to {}",
                link.lowest
            );
            assert!(
                link.longest_queue < 200_000,
                "busy={busy_us} queued {} us",
                link.longest_queue
            );
            // Typing alone brings the rate back before the next scroll.
            let restored = link.run(5, 1_000_000_000, busy_us, lan_typing);
            assert!(restored >= LAN_START, "busy={busy_us} stuck at {restored}");
        }
    }

    #[test]
    fn light_traffic_does_not_raise_an_untested_local_rate() {
        let mut link = Lan::new();
        assert!(link.run(30, 1_000_000_000, 5_000, lan_typing) < LAN_START * 11 / 10);
        // Video that fills the link does.
        assert!(link.run(5, 1_000_000_000, 5_000, lan_video) > LAN_START * 2);
    }
}
