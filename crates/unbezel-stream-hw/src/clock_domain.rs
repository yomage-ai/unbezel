/// Re-anchors a `ScreenCaptureKit` `CLOCK_UPTIME_RAW` microsecond timestamp into the process-local
/// [`crate::monotonic_now_us`] clock domain used by `UspSender` (`SettleRefine`, `HybridFrameView`, and
/// `SendTimestampTracker`). Clamps queue age to `500 ms` so sleep/wake discontinuities cannot
/// inject multi-second OWD spikes.
pub(crate) fn sck_uptime_ts_to_monotonic_us(
    sck_capture_ts_us: u64,
    sck_now_us: u64,
    rust_now_us: u64,
) -> u64 {
    const MAX_SCK_QUEUE_AGE_US: u64 = 500_000;
    let queue_age_us = sck_now_us
        .saturating_sub(sck_capture_ts_us)
        .min(MAX_SCK_QUEUE_AGE_US);
    rust_now_us.saturating_sub(queue_age_us)
}

#[cfg(test)]
#[path = "../../../formal/usp/replay.rs"]
mod replay;

#[test]
#[ignore = "scripts/verify-usp.py supplies the TLC table"]
fn tlc_clock_domain() {
    replay::check("ClockDomain", |[process, boot, encoded_age, stamp]| {
        for extra in [0, 1u64 << 32, 1u64 << 43] {
            let now = boot + process + extra;
            let captured = now + 10_000 - encoded_age;
            assert_eq!(sck_uptime_ts_to_monotonic_us(captured, now, process), stamp);
            // Next SettleRefine uses process time. The 32-bit header may wrap between frames.
            let wire_now = (1u64 << 32) + process - 1;
            let video = sck_uptime_ts_to_monotonic_us(captured, now, wire_now);
            // Delivery is timed from departure, on the same clock as the capture.
            assert!(video <= wire_now, "a packet left before its capture");
            // WAN deferral can skip several slots before a full video retry
            // permits refinement. Do not re-anchor to the old capture time.
            for slots in [1, 2, 17, 60] {
                let settle = wire_now + slots * 16_667;
                let elapsed = (settle as u32).wrapping_sub(video as u32);
                assert_eq!(
                    u64::from(elapsed),
                    slots * 16_667 + encoded_age.saturating_sub(10_000).min(500_000)
                );
            }
        }
    });
}
