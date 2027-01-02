//! Non-blocking per-peer priority control writer, wrap-safe datagram sequence guard,
//! and adaptive input micro-coalescing shared by `DeskHubRuntime` and `LivePeerRuntime`.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{
    sync::mpsc::{self, error::TrySendError},
    task::JoinHandle,
};
use unbezel_platform::PlatformEvent;
use unbezel_proto::ControlMessage;
use unbezel_transport::PeerSession;

/// High-priority control queue capacity (latency-critical input, focus, acks, RPC responses).
pub(crate) const HIGH_PRIORITY_CONTROL_CAP: usize = 256;
/// Normal-priority control queue capacity (heartbeats, foreground app updates, offers, requests).
/// Sized to absorb healthy-peer bursts (e.g. 256-frame broadcasts) while strictly bounding memory.
pub(crate) const NORMAL_PRIORITY_CONTROL_CAP: usize = 512;
/// Minimum spare capacity reserved in the normal-priority control queue so best-effort
/// notifications can never fill the lane or trigger backpressure disconnects on critical frames.
pub(crate) const LOW_PRIORITY_CONTROL_HEADROOM: usize = 64;
/// Maximum time a single control frame write may block before isolating the peer.
pub(crate) const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
/// Upper bound on consecutive `PointerDelta` or `Scroll` events coalesced per loop wakeup.
const MAX_COALESCE_BATCH: usize = 256;

struct QueuedControl {
    msg: ControlMessage,
    expires_at: Option<Instant>,
}

/// Non-blocking handle to a peer's dedicated priority control writer task.
#[derive(Debug, Clone)]
pub(crate) struct PeerControlTx {
    high_tx: mpsc::Sender<QueuedControl>,
    normal_tx: mpsc::Sender<QueuedControl>,
    disconnect_signaled: Arc<AtomicBool>,
}

#[cfg(test)]
pub(crate) struct TestPeerControlRx {
    high_rx: mpsc::Receiver<QueuedControl>,
    normal_rx: mpsc::Receiver<QueuedControl>,
}

#[cfg(test)]
impl TestPeerControlRx {
    pub(crate) fn try_recv(&mut self) -> Option<ControlMessage> {
        self.high_rx
            .try_recv()
            .or_else(|_| self.normal_rx.try_recv())
            .ok()
            .map(|q| q.msg)
    }
}

#[cfg(test)]
impl PeerControlTx {
    pub(crate) fn for_test_channel() -> (Self, TestPeerControlRx) {
        let (high_tx, high_rx) = mpsc::channel(HIGH_PRIORITY_CONTROL_CAP);
        let (normal_tx, normal_rx) = mpsc::channel(NORMAL_PRIORITY_CONTROL_CAP);
        (
            Self {
                high_tx,
                normal_tx,
                disconnect_signaled: Arc::new(AtomicBool::new(false)),
            },
            TestPeerControlRx { high_rx, normal_rx },
        )
    }
}

impl PeerControlTx {
    /// Attempts to enqueue `msg` onto the appropriate priority lane without blocking.
    ///
    /// Returns `Err(reason)` if the peer's queue overflowed (slow peer backpressure) or
    /// the writer task already terminated.
    pub(crate) fn try_send(&self, msg: ControlMessage) -> Result<(), String> {
        self.try_send_with_expiry(msg, None)
    }

    /// Enqueues `msg` with an optional wall-clock expiration deadline enforced right before
    /// the control writer transmits it on the QUIC stream.
    pub(crate) fn try_send_with_expiry(
        &self,
        msg: ControlMessage,
        expires_at: Option<Instant>,
    ) -> Result<(), String> {
        if expires_at.is_some_and(|exp| Instant::now() >= exp) {
            return Err("control message expired before enqueue".to_owned());
        }
        let tx = if is_high_priority(&msg) {
            &self.high_tx
        } else {
            &self.normal_tx
        };
        match tx.try_send(QueuedControl { msg, expires_at }) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err("slow peer control backpressure".to_owned()),
            Err(TrySendError::Closed(_)) => Err("peer control writer closed".to_owned()),
        }
    }

    /// Enqueues a best-effort normal-priority control frame without blocking, without touching
    /// the high-priority input lane, and without disconnecting on queue backpressure.
    ///
    /// Returns `false` and drops the frame if fewer than [`LOW_PRIORITY_CONTROL_HEADROOM`] slots
    /// remain in the normal queue or the writer task has terminated.
    pub(crate) fn try_send_low_priority(&self, msg: ControlMessage) -> bool {
        if self.normal_tx.capacity() < LOW_PRIORITY_CONTROL_HEADROOM {
            return false;
        }
        self.normal_tx
            .try_send(QueuedControl {
                msg,
                expires_at: None,
            })
            .is_ok()
    }

    /// Returns `true` once per peer connection so duplicate disconnect events are suppressed.
    pub(crate) fn mark_disconnect_signaled(&self) -> bool {
        self.disconnect_signaled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// Classifies latency-critical control frames that must preempt bulk/telemetry control traffic.
pub(crate) const fn is_high_priority(msg: &ControlMessage) -> bool {
    matches!(
        msg,
        ControlMessage::FileDrag(_)
            | ControlMessage::Key { .. }
            | ControlMessage::MouseButton { .. }
            | ControlMessage::MouseButtonAt { .. }
            | ControlMessage::InputText { .. }
            | ControlMessage::InputFeedback { .. }
            | ControlMessage::FocusEnter { .. }
            | ControlMessage::FocusLeave { .. }
            | ControlMessage::ReleaseAllInputs
            | ControlMessage::ModifierSync { .. }
            | ControlMessage::HeartbeatAck { .. }
            | ControlMessage::AgentStateResponse { .. }
            | ControlMessage::AgentActionResponse(_)
            | ControlMessage::AgentCaptureError { .. }
            | ControlMessage::CapabilitiesResponse { .. }
            | ControlMessage::FileOpResp(_)
            | ControlMessage::RemoteCommandDone(_)
            | ControlMessage::RemoteCommandCancel { .. }
            | ControlMessage::DiagnosticsResponse(_)
            // `Ready` must be the first message on a connection that replaces another.
            | ControlMessage::WanP2pSignal(_)
    )
}

/// Spawns a dedicated per-peer control writer task that drains high-priority messages before
/// normal-priority messages and isolates stalled peers via [`CONTROL_WRITE_TIMEOUT`].
pub(crate) fn spawn_peer_control_writer<F>(
    session: PeerSession,
    on_disconnect: F,
) -> (PeerControlTx, JoinHandle<()>)
where
    F: FnOnce(String) + Send + 'static,
{
    let (high_tx, mut high_rx) = mpsc::channel::<QueuedControl>(HIGH_PRIORITY_CONTROL_CAP);
    let (normal_tx, mut normal_rx) = mpsc::channel::<QueuedControl>(NORMAL_PRIORITY_CONTROL_CAP);
    let disconnect_signaled = Arc::new(AtomicBool::new(false));
    let signaled_for_task = Arc::clone(&disconnect_signaled);

    let handle = tokio::spawn(async move {
        let mut on_disconnect = Some(on_disconnect);
        loop {
            let queued = tokio::select! {
                biased;
                Some(m) = high_rx.recv() => m,
                Some(m) = normal_rx.recv() => m,
                else => break,
            };
            let write_timeout = if let Some(exp) = queued.expires_at {
                let Some(remaining) = exp.checked_duration_since(Instant::now()) else {
                    // Drop expired time-sensitive control messages (e.g. timed-out OTPs)
                    // without sending them to the peer.
                    continue;
                };
                CONTROL_WRITE_TIMEOUT.min(remaining)
            } else {
                CONTROL_WRITE_TIMEOUT
            };
            let msg = queued.msg;

            match tokio::time::timeout(write_timeout, session.send_control(&msg)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let reason = format!("control write error: {e}");
                    if signaled_for_task
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                        && let Some(cb) = on_disconnect.take()
                    {
                        cb(reason.clone());
                    }
                    session.close(&reason);
                    break;
                }
                Err(_) => {
                    let reason = "slow peer control backpressure".to_owned();
                    if signaled_for_task
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                        && let Some(cb) = on_disconnect.take()
                    {
                        cb(reason.clone());
                    }
                    session.close(&reason);
                    break;
                }
            }
        }
    });

    (
        PeerControlTx {
            high_tx,
            normal_tx,
            disconnect_signaled,
        },
        handle,
    )
}

/// Wrap-safe RFC 1982 monotonic sequence check rejecting stale or duplicate datagram warps.
#[cfg(test)]
pub(crate) const fn accept_monotonic_seq(last: &mut Option<u32>, seq: u32) -> bool {
    match *last {
        None => {
            *last = Some(seq);
            true
        }
        Some(prev) => {
            if seq.wrapping_sub(prev).cast_signed() > 0 {
                *last = Some(seq);
                true
            } else {
                false
            }
        }
    }
}

/// Capability probe advertised over existing v3 `TableSyncRequest` indicating that the peer
/// implements generation-aware deduplication of paired Lane-1 `PointerWarp` + Lane-2 `FocusEnter`
/// / `FocusLeave` frames. Legacy v3 peers ignore this probe and receive only `FocusEnter`.
pub(crate) const ENTRY_WARP_CAP_PROBE: &str = "__unbezel_entry_warp_v1__";

/// Capability probe advertised over existing v3 `TableSyncRequest` indicating that the peer
/// handles atomic `ControlMessage::MouseButtonAt` frames for remote-window / slide-viewport clicks.
pub(crate) const MOUSE_BUTTON_AT_CAP_PROBE: &str = "__unbezel_mouse_button_at_v1__";

/// Decision returned by [`EntryWarpTracker::observe_entry`] unifying Lane-1 `PointerWarp` and
/// Lane-2 `FocusEnter` / `FocusLeave` by focus generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WarpDecision {
    /// New monotonic focus generation / warp sequence: execute `warp_absolute`.
    Accept,
    /// Exact companion duplicate for the already-processed or already-left generation: skip
    /// without counting as an out-of-order error or reacquiring an input lease.
    Duplicate,
    /// Strictly older out-of-order warp: drop and record as stale warp.
    Stale,
}

/// Generation-aware state tracker unifying paired Lane-1 `PointerWarp`, Lane-2 `FocusEnter`,
/// Lane-2 `FocusLeave`, and Lane-1 motion frames (`PointerDelta` / `Scroll`) across
/// `DeskHubRuntime` and `LivePeerRuntime`.
///
/// Tracks the active focus generation separately from the highest completed (left) generation so:
/// 1. Companion `PointerWarp` / `FocusEnter` frames for the same generation deduplicate cleanly.
/// 2. Delayed Lane-1 `PointerDelta` / `Scroll` arriving after `FocusLeave` cannot move the cursor
///    or reacquire a control lease for a completed generation.
/// 3. During rapid leave + re-entry, if the newer generation's `PointerWarp(N+2)` overtakes the
///    older `FocusLeave(N)`, the stale `FocusLeave(N)` is ignored instead of tearing down `N+2`'s
///    control lease and held inputs.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct EntryWarpTracker {
    active_gen: Option<u32>,
    completed_gen: Option<u32>,
}

impl EntryWarpTracker {
    const fn highest_known(&self) -> Option<u32> {
        match (self.active_gen, self.completed_gen) {
            (None, None) => None,
            (Some(a), None) => Some(a),
            (None, Some(c)) => Some(c),
            (Some(a), Some(c)) => {
                if a.wrapping_sub(c).cast_signed() >= 0 {
                    Some(a)
                } else {
                    Some(c)
                }
            }
        }
    }

    pub(crate) const fn observe_entry(&mut self, seq: u32) -> WarpDecision {
        match self.highest_known() {
            None => {
                self.active_gen = Some(seq);
                WarpDecision::Accept
            }
            Some(prev) => {
                let diff = seq.wrapping_sub(prev).cast_signed();
                if diff > 0 {
                    self.active_gen = Some(seq);
                    WarpDecision::Accept
                } else if diff == 0 {
                    WarpDecision::Duplicate
                } else {
                    WarpDecision::Stale
                }
            }
        }
    }

    /// Records `FocusLeave(generation)`.
    ///
    /// Returns `true` when this leave should release the peer's active control lease and held
    /// inputs, or `false` when a strictly newer generation is already active (stale leave frame
    /// that arrived after rapid re-entry's `PointerWarp`).
    pub(crate) const fn observe_leave(&mut self, generation: u32) -> bool {
        self.completed_gen = match self.completed_gen {
            None => Some(generation),
            Some(prev) => {
                if generation.wrapping_sub(prev).cast_signed() > 0 {
                    Some(generation)
                } else {
                    Some(prev)
                }
            }
        };
        if let Some(active) = self.active_gen {
            if active.wrapping_sub(generation).cast_signed() > 0 {
                // Newer generation is already active: preserve its lease & held inputs.
                return false;
            }
            self.active_gen = None;
        }
        true
    }

    pub(crate) const fn has_generation(&self) -> bool {
        self.active_gen.is_some() || self.completed_gen.is_some()
    }

    /// Close the active generation on takeover or timeout. Legacy connections
    /// that never sent an entry must still be able to initiate ordinary input.
    pub(crate) const fn retire_active(&mut self) {
        if self.active_gen.is_some() {
            self.force_revoke();
        }
    }

    /// Ungenerated input is valid before the first entry (legacy), or while
    /// the latest generation is active. A completed generation stays closed.
    pub(crate) const fn allows_input(&self) -> bool {
        self.active_gen.is_some() || self.completed_gen.is_none()
    }

    /// Returns `true` when `seq` belongs to the currently open control session (not closed by a
    /// `FocusLeave` / `force_revoke` at or after `seq`).
    pub(crate) const fn is_live_after_completed(&self, seq: u32) -> bool {
        if !self.allows_input() {
            return false;
        }
        match self.completed_gen {
            None => true,
            Some(c) => seq.wrapping_sub(c).cast_signed() > 0,
        }
    }

    /// Returns `true` when an active generation strictly newer than `seq` has already been observed
    /// (e.g. a subsequent Lane-1 `PointerWarp` overtook a Lane-0 `MouseButtonAt`).
    pub(crate) const fn active_gen_is_newer_than(&self, seq: u32) -> bool {
        match self.active_gen {
            Some(active) => active.wrapping_sub(seq).cast_signed() > 0,
            None => false,
        }
    }

    /// Immediately revokes motion eligibility (e.g. on controlled-side `Esc×3` emergency escape)
    /// until the remote peer starts a strictly newer focus generation.
    pub(crate) const fn force_revoke(&mut self) {
        self.completed_gen = match self.highest_known() {
            Some(seq) => Some(seq),
            None => Some(0),
        };
        self.active_gen = None;
    }
}

/// Maximum per-axis displacement folded into one receiver-side `PointerDelta` batch so OS
/// pointer acceleration (e.g. Windows Enhanced Pointer Precision) is not distorted.
const MAX_COALESCED_RX_DELTA_PX: f32 = 128.0;
/// Maximum per-axis scroll units folded into one receiver-side `Scroll` batch.
const MAX_COALESCED_RX_SCROLL_UNITS: f32 = 16.0;

/// Returns `true` only when `(ndx, ndy)` can be folded into `(total_dx, total_dy)` without
/// collapsing an edge-sensitive direction reversal or exceeding [`MAX_COALESCED_RX_DELTA_PX`].
pub(crate) fn can_coalesce_rx_delta(total_dx: f32, total_dy: f32, ndx: f32, ndy: f32) -> bool {
    if !total_dx.is_finite() || !total_dy.is_finite() || !ndx.is_finite() || !ndy.is_finite() {
        return false;
    }
    if (total_dx * ndx) < 0.0 || (total_dy * ndy) < 0.0 {
        return false;
    }
    (total_dx + ndx).abs() <= MAX_COALESCED_RX_DELTA_PX
        && (total_dy + ndy).abs() <= MAX_COALESCED_RX_DELTA_PX
}

/// Returns `true` only when consecutive receiver-side `Scroll` deltas can be folded together
/// without collapsing a direction reversal or exceeding [`MAX_COALESCED_RX_SCROLL_UNITS`].
pub(crate) fn can_coalesce_rx_scroll(total_dx: f32, total_dy: f32, ndx: f32, ndy: f32) -> bool {
    if !total_dx.is_finite() || !total_dy.is_finite() || !ndx.is_finite() || !ndy.is_finite() {
        return false;
    }
    if (total_dx * ndx) < 0.0 || (total_dy * ndy) < 0.0 {
        return false;
    }
    (total_dx + ndx).abs() <= MAX_COALESCED_RX_SCROLL_UNITS
        && (total_dy + ndy).abs() <= MAX_COALESCED_RX_SCROLL_UNITS
}

/// Drains immediately queued consecutive `PointerDelta` or `Scroll` events from `rx` into a
/// single summed event without reordering any non-matching event.
///
/// Returns `(coalesced_event, next_unmatched_event)`.
pub(crate) fn coalesce_platform_event(
    first: PlatformEvent,
    rx: &mut mpsc::UnboundedReceiver<PlatformEvent>,
) -> (PlatformEvent, Option<PlatformEvent>) {
    let (ev, next, _) = coalesce_platform_event_with_count(first, rx);
    (ev, next)
}

/// Variant of [`coalesce_platform_event`] that also returns how many events were merged (`>= 1`).
pub(crate) fn coalesce_platform_event_with_count(
    first: PlatformEvent,
    rx: &mut mpsc::UnboundedReceiver<PlatformEvent>,
) -> (PlatformEvent, Option<PlatformEvent>, usize) {
    match first {
        PlatformEvent::PointerDelta {
            mut dx_px,
            mut dy_px,
            mut now_ms,
        } => {
            let mut next_unmatched = None;
            let mut merged = 1usize;
            while merged < MAX_COALESCE_BATCH {
                match rx.try_recv() {
                    Ok(PlatformEvent::PointerDelta {
                        dx_px: d_x,
                        dy_px: d_y,
                        now_ms: ts,
                    }) => {
                        dx_px += d_x;
                        dy_px += d_y;
                        now_ms = ts;
                        merged += 1;
                    }
                    Ok(other) => {
                        next_unmatched = Some(other);
                        break;
                    }
                    Err(_) => break,
                }
            }
            (
                PlatformEvent::PointerDelta {
                    dx_px,
                    dy_px,
                    now_ms,
                },
                next_unmatched,
                merged,
            )
        }
        PlatformEvent::Scroll {
            mut dx,
            mut dy,
            mut now_ms,
        } => {
            let mut next_unmatched = None;
            let mut merged = 1usize;
            while merged < MAX_COALESCE_BATCH {
                match rx.try_recv() {
                    Ok(PlatformEvent::Scroll {
                        dx: d_x,
                        dy: d_y,
                        now_ms: ts,
                    }) => {
                        dx += d_x;
                        dy += d_y;
                        now_ms = ts;
                        merged += 1;
                    }
                    Ok(other) => {
                        next_unmatched = Some(other);
                        break;
                    }
                    Err(_) => break,
                }
            }
            (
                PlatformEvent::Scroll { dx, dy, now_ms },
                next_unmatched,
                merged,
            )
        }
        other => (other, None, 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::{ButtonState, MouseButton};

    #[test]
    fn monotonic_seq_rejects_stale_and_handles_wrap() {
        let mut last = None;
        assert!(accept_monotonic_seq(&mut last, 10));
        assert!(!accept_monotonic_seq(&mut last, 5));
        assert!(!accept_monotonic_seq(&mut last, 10));
        assert!(accept_monotonic_seq(&mut last, 11));

        let mut wrap = Some(u32::MAX - 2);
        assert!(accept_monotonic_seq(&mut wrap, u32::MAX));
        assert!(accept_monotonic_seq(&mut wrap, 1));
        assert!(!accept_monotonic_seq(&mut wrap, u32::MAX));
    }

    #[test]
    fn coalesce_preserves_total_displacement_and_order() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(PlatformEvent::PointerDelta {
            dx_px: 2.5,
            dy_px: -1.0,
            now_ms: 1,
        })
        .unwrap();
        tx.send(PlatformEvent::PointerDelta {
            dx_px: 3.5,
            dy_px: 4.0,
            now_ms: 2,
        })
        .unwrap();
        tx.send(PlatformEvent::MouseButton {
            button: MouseButton::Left,
            state: ButtonState::Down,
        })
        .unwrap();
        tx.send(PlatformEvent::PointerDelta {
            dx_px: 10.0,
            dy_px: 10.0,
            now_ms: 3,
        })
        .unwrap();

        let first = rx.try_recv().unwrap();
        let (coalesced, next) = coalesce_platform_event(first, &mut rx);
        match coalesced {
            PlatformEvent::PointerDelta {
                dx_px,
                dy_px,
                now_ms,
            } => {
                assert!((dx_px - 6.0).abs() < 1e-5);
                assert!((dy_px - 3.0).abs() < 1e-5);
                assert_eq!(now_ms, 2);
            }
            other => panic!("expected coalesced PointerDelta, got {other:?}"),
        }
        assert!(matches!(
            next,
            Some(PlatformEvent::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Down
            })
        ));
        // The delta AFTER the mouse button must still sit untouched in the channel!
        assert!(matches!(
            rx.try_recv(),
            Ok(PlatformEvent::PointerDelta { dx_px, .. }) if (dx_px - 10.0).abs() < 1e-5
        ));
    }

    #[test]
    fn entry_warp_tracker_handles_all_arrival_orders_leave_and_reentry() {
        // Order 1: Lane-1 PointerWarp first -> delayed Lane-2 FocusEnter -> duplicate skipped.
        let mut t = EntryWarpTracker::default();
        assert!(t.allows_input());
        assert_eq!(t.observe_entry(1), WarpDecision::Accept);
        assert!(t.allows_input());
        assert_eq!(t.observe_entry(1), WarpDecision::Duplicate);
        // Leave gen 1 -> motion blocked until newer generation enters:
        assert!(t.observe_leave(1));
        assert!(!t.allows_input());
        assert_eq!(t.observe_entry(1), WarpDecision::Duplicate);
        assert!(!t.allows_input());
        // Rapid re-entry gen 3 -> accepted and motion allowed again:
        assert_eq!(t.observe_entry(3), WarpDecision::Accept);
        assert!(t.allows_input());
        // Old stale warp seq 2 rejected as Stale:
        assert_eq!(t.observe_entry(2), WarpDecision::Stale);

        // Order 2: FocusEnter(1) -> FocusLeave(1) -> delayed PointerWarp(1) rejected (no reacquire).
        let mut t2 = EntryWarpTracker::default();
        assert_eq!(t2.observe_entry(1), WarpDecision::Accept);
        assert!(t2.observe_leave(1));
        assert!(!t2.allows_input());
        assert_eq!(t2.observe_entry(1), WarpDecision::Duplicate);
        assert!(!t2.allows_input());

        // Order 3: Rapid re-entry where newer PointerWarp(3) overtakes stale FocusLeave(1):
        // stale FocusLeave(1) MUST return false and keep gen 3 active!
        let mut t3 = EntryWarpTracker::default();
        assert_eq!(t3.observe_entry(1), WarpDecision::Accept);
        assert_eq!(t3.observe_entry(3), WarpDecision::Accept);
        assert!(
            !t3.observe_leave(1),
            "obsolete FocusLeave(1) must not tear down active gen 3"
        );
        assert!(t3.allows_input(), "gen 3 must remain active");
        assert_eq!(t3.observe_entry(3), WarpDecision::Duplicate);
        assert!(t3.allows_input());
        assert!(t3.observe_leave(3), "matching FocusLeave(3) releases gen 3");
        assert!(!t3.allows_input());

        // Order 4: FocusLeave(5) arrives before any delayed PointerWarp(5):
        let mut t4 = EntryWarpTracker::default();
        assert!(t4.observe_leave(5));
        assert!(!t4.allows_input());
        assert_eq!(t4.observe_entry(5), WarpDecision::Duplicate);
        assert!(!t4.allows_input());
        assert_eq!(t4.observe_entry(4), WarpDecision::Stale);
        assert_eq!(t4.observe_entry(7), WarpDecision::Accept);
        assert!(t4.allows_input());
    }

    #[test]
    fn rx_delta_coalescing_preserves_direction_reversals_and_magnitude_cap() {
        assert!(can_coalesce_rx_delta(10.0, 0.0, 20.0, 0.0));
        assert!(can_coalesce_rx_delta(-10.0, 5.0, -5.0, 0.0));
        // Direction reversal on X (e.g. slammed into right edge then pulled left) must split:
        assert!(!can_coalesce_rx_delta(100.0, 0.0, -100.0, 0.0));
        // Direction reversal on Y must split:
        assert!(!can_coalesce_rx_delta(0.0, -12.0, 0.0, 4.0));
        // Oversized single-axis sum must split to preserve OS acceleration curves:
        assert!(!can_coalesce_rx_delta(80.0, 0.0, 80.0, 0.0));
    }

    #[test]
    fn rx_scroll_coalescing_preserves_direction_reversals_and_unit_cap() {
        assert!(can_coalesce_rx_scroll(0.0, -0.3, 0.0, -0.4));
        assert!(can_coalesce_rx_scroll(0.2, -0.5, 0.3, 0.0));
        // Direction reversal on Y or X must split:
        assert!(!can_coalesce_rx_scroll(0.0, -0.5, 0.0, 0.2));
        assert!(!can_coalesce_rx_scroll(0.5, 0.0, -0.2, 0.0));
        // Oversized scroll sum must split:
        assert!(!can_coalesce_rx_scroll(0.0, -10.0, 0.0, -8.0));
        // Non-finite inputs must never coalesce:
        assert!(!can_coalesce_rx_scroll(0.0, f32::NAN, 0.0, -1.0));
        assert!(!can_coalesce_rx_scroll(0.0, -1.0, 0.0, f32::INFINITY));
    }

    #[test]
    fn device_notifications_are_normal_priority_and_preserve_control_headroom() {
        let notif =
            ControlMessage::DeviceNotification(Box::new(unbezel_proto::DeviceNotification {
                notification_id: "n-1".to_owned(),
                app_id: "com.example.chat".to_owned(),
                app_name: "Chat".to_owned(),
                unread_count: Some(1),
                summary: Some("1 条新消息".to_owned()),
                kind: unbezel_proto::NotificationKind::AppAlert,
                timestamp_ms: 1,
            }));
        let dismiss = ControlMessage::DeviceNotificationDismiss(Box::new(
            unbezel_proto::DeviceNotificationDismiss::by_app("com.example.chat", 2),
        ));
        assert!(!is_high_priority(&notif));
        assert!(!is_high_priority(&dismiss));

        let (high_tx, _high_rx) = mpsc::channel::<QueuedControl>(HIGH_PRIORITY_CONTROL_CAP);
        let (normal_tx, _normal_rx) = mpsc::channel::<QueuedControl>(NORMAL_PRIORITY_CONTROL_CAP);
        let control = PeerControlTx {
            high_tx,
            normal_tx,
            disconnect_signaled: Arc::new(AtomicBool::new(false)),
        };

        let expected_allowed = NORMAL_PRIORITY_CONTROL_CAP - LOW_PRIORITY_CONTROL_HEADROOM + 1;
        let mut sent = 0usize;
        for _ in 0..NORMAL_PRIORITY_CONTROL_CAP {
            if control.try_send_low_priority(notif.clone()) {
                sent += 1;
            }
        }
        assert_eq!(sent, expected_allowed);
        // Critical normal-lane control messages still have headroom and never backpressure-disconnect.
        for _ in 0..(LOW_PRIORITY_CONTROL_HEADROOM - 1) {
            assert!(
                control
                    .try_send(ControlMessage::Heartbeat { sent_at_ms: 1 })
                    .is_ok()
            );
        }
        // High-priority input lane remains completely empty and unblocked.
        assert!(control.try_send(ControlMessage::ReleaseAllInputs).is_ok());
    }
}
