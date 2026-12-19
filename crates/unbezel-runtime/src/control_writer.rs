//! Non-blocking per-peer priority control writer, wrap-safe datagram sequence guard,
//! and adaptive input micro-coalescing shared by `DeskHubRuntime` and `LivePeerRuntime`.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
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
/// Maximum time a single control frame write may block before isolating the peer.
pub(crate) const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
/// Upper bound on consecutive `PointerDelta` or `Scroll` events coalesced per loop wakeup.
const MAX_COALESCE_BATCH: usize = 256;

/// Non-blocking handle to a peer's dedicated priority control writer task.
#[derive(Debug, Clone)]
pub(crate) struct PeerControlTx {
    high_tx: mpsc::Sender<ControlMessage>,
    normal_tx: mpsc::Sender<ControlMessage>,
    disconnect_signaled: Arc<AtomicBool>,
}

impl PeerControlTx {
    /// Attempts to enqueue `msg` onto the appropriate priority lane without blocking.
    ///
    /// Returns `Err(reason)` if the peer's queue overflowed (slow peer backpressure) or
    /// the writer task already terminated.
    pub(crate) fn try_send(&self, msg: ControlMessage) -> Result<(), String> {
        let tx = if is_high_priority(&msg) {
            &self.high_tx
        } else {
            &self.normal_tx
        };
        match tx.try_send(msg) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err("slow peer control backpressure".to_owned()),
            Err(TrySendError::Closed(_)) => Err("peer control writer closed".to_owned()),
        }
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
        ControlMessage::Key { .. }
            | ControlMessage::MouseButton { .. }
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
    let (high_tx, mut high_rx) = mpsc::channel::<ControlMessage>(HIGH_PRIORITY_CONTROL_CAP);
    let (normal_tx, mut normal_rx) = mpsc::channel::<ControlMessage>(NORMAL_PRIORITY_CONTROL_CAP);
    let disconnect_signaled = Arc::new(AtomicBool::new(false));
    let signaled_for_task = Arc::clone(&disconnect_signaled);

    let handle = tokio::spawn(async move {
        let mut on_disconnect = Some(on_disconnect);
        loop {
            let msg = tokio::select! {
                biased;
                Some(m) = high_rx.recv() => m,
                Some(m) = normal_rx.recv() => m,
                else => break,
            };

            match tokio::time::timeout(CONTROL_WRITE_TIMEOUT, session.send_control(&msg)).await {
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
            (PlatformEvent::Scroll { dx, dy, now_ms }, next_unmatched, merged)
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
}
