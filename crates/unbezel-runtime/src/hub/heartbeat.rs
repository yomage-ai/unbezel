//! Only a mutually capable pair can slow down. The endpoint that opened the
//! session probes first; its peer answers and only probes if it hears nothing.
use std::time::{Duration, Instant};

pub(super) const PROBE: &str = "\0unbezel_idle_heartbeat_v1";
const IDLE: Duration = Duration::from_secs(3);
const QUIET_AFTER: Duration = Duration::from_secs(60);
const QUIET: Duration = Duration::from_secs(15);
const FALLBACK: Duration = Duration::from_secs(1);
pub(crate) const IDLE_TIMEOUT_MS: u64 = 35_000;

pub(super) struct Heartbeat {
    pub(super) negotiated: bool,
    last_work: Instant,
    last_reply: Instant,
    checked: Instant,
    bulk: u64,
}

impl Heartbeat {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            negotiated: false,
            last_work: now,
            last_reply: now,
            checked: now,
            bulk: 0,
        }
    }

    pub(super) fn received(&mut self, now: Instant, heartbeat: bool) {
        if heartbeat {
            self.last_reply = now;
        } else {
            self.last_work = now;
        }
    }

    pub(super) fn due(
        &mut self,
        now: Instant,
        outbound: bool,
        input: bool,
        frames: impl FnOnce() -> u64,
    ) -> bool {
        if !self.negotiated || input {
            self.last_work = now;
            self.checked = now;
            return true;
        }
        let idle = now.saturating_duration_since(self.last_work);
        let delay = if idle >= QUIET_AFTER { QUIET } else { IDLE };
        let grace = if outbound { Duration::ZERO } else { FALLBACK };
        if now.saturating_duration_since(self.checked.max(self.last_reply)) < delay + grace {
            return false;
        }
        self.checked = now;
        let count = frames();
        let transferring = count != self.bulk;
        self.bulk = count;
        if transferring {
            self.last_work = now;
        }
        // Bulk traffic can postpone a check but cannot mask a stuck control
        // stream forever. Only actual heartbeat replies reset that watchdog.
        (!transferring && idle >= delay)
            || now.saturating_duration_since(self.last_reply) >= QUIET + grace
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_and_control_keep_fast_checks_but_idle_pairs_have_one_initiator() {
        let start = Instant::now();
        let at = |n| start + Duration::from_secs(n);
        let mut hb = Heartbeat::new(start);
        assert!(hb.due(start, true, false, || unreachable!()));
        hb.negotiated = true;
        assert!(!hb.due(at(2), true, false, || unreachable!()));
        assert!(hb.due(at(3), true, false, || 0));
        assert!(!hb.due(at(6), false, false, || 0));
        assert!(hb.due(at(7), false, false, || 0));
        hb.received(at(59), true);
        assert!(!hb.due(at(73), true, false, || 0));
        assert!(hb.due(at(74), true, false, || 0));
        assert!(hb.due(at(74), false, true, || unreachable!()));
        assert!(hb.due(at(77), true, false, || 0));
    }

    #[test]
    fn active_streams_delay_but_do_not_disable_liveness_checks() {
        let start = Instant::now();
        let mut hb = Heartbeat::new(start);
        hb.negotiated = true;
        for n in 1..=5 {
            assert_eq!(
                hb.due(start + Duration::from_secs(n * 3), true, false, || n),
                n == 5
            );
        }
    }
}
