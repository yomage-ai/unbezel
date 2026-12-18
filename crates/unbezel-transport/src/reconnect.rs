use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::{
    sync::{Mutex, mpsc, watch},
    time,
};
use unbezel_proto::{ControlMessage, DatagramFrame, DeviceInfo};

use crate::{
    error::TransportError,
    identity::PeerFingerprint,
    quic::{PeerSession, QuicNode},
};

/// Reconnect and liveness supervision policy for self-healing LAN links.
#[derive(Debug, Clone, Copy)]
pub struct ReconnectPolicy {
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(8),
            max_backoff: Duration::from_millis(800),
            heartbeat_interval: Duration::from_millis(100),
            heartbeat_timeout: Duration::from_millis(300),
        }
    }
}

/// Events emitted by [`ManagedPeerLink`] to higher layers (`DeskEngine` / CLI).
#[derive(Debug, Clone)]
pub enum LinkEvent {
    Connected {
        device: DeviceInfo,
        fingerprint: PeerFingerprint,
        addr: SocketAddr,
    },
    Disconnected {
        addr: SocketAddr,
        reason: String,
    },
    Control(ControlMessage),
    Datagram(DatagramFrame),
}

/// Self-healing QUIC peer supervisor that automatically recovers from sleep/Wi-Fi switches/restarts.
#[derive(Debug)]
pub struct ManagedPeerLink {
    active: Arc<Mutex<Option<PeerSession>>>,
    addr_tx: watch::Sender<SocketAddr>,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl ManagedPeerLink {
    pub fn spawn(
        node: QuicNode,
        target_addr: SocketAddr,
        policy: ReconnectPolicy,
    ) -> (Self, mpsc::UnboundedReceiver<LinkEvent>) {
        let active: Arc<Mutex<Option<PeerSession>>> = Arc::new(Mutex::new(None));
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (addr_tx, addr_rx) = watch::channel(target_addr);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let task = tokio::spawn(run_supervisor(
            node,
            addr_rx,
            policy,
            Arc::clone(&active),
            event_tx,
            shutdown_rx,
        ));

        (
            Self {
                active,
                addr_tx,
                shutdown_tx,
                task,
            },
            event_rx,
        )
    }

    /// Updates the peer's target address (e.g., when mDNS reports a new IP/port after Wi-Fi switch).
    pub fn update_addr(&self, new_addr: SocketAddr) {
        let _ = self.addr_tx.send(new_addr);
    }

    pub async fn send_datagram(&self, frame: &DatagramFrame) -> Result<(), TransportError> {
        let guard = self.active.lock().await;
        let session = guard.as_ref().ok_or(TransportError::Disconnected)?;
        session.send_datagram(frame)
    }

    pub async fn send_control(&self, msg: &ControlMessage) -> Result<(), TransportError> {
        let session = {
            let guard = self.active.lock().await;
            guard.clone().ok_or(TransportError::Disconnected)?
        };
        session.send_control(msg).await
    }

    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(session) = self.active.lock().await.take() {
            session.close("shutdown");
        }
        let _ = self.task.await;
    }
}

async fn run_supervisor(
    node: QuicNode,
    mut addr_rx: watch::Receiver<SocketAddr>,
    policy: ReconnectPolicy,
    active: Arc<Mutex<Option<PeerSession>>>,
    event_tx: mpsc::UnboundedSender<LinkEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut backoff = policy.initial_backoff;
    let mut consecutive_failures: u32 = 0;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let target_addr = *addr_rx.borrow_and_update();

        let connect_result = tokio::select! {
            _ = shutdown_rx.changed() => break,
            res = node.connect(target_addr) => res,
        };

        if let Ok(session) = connect_result {
            backoff = policy.initial_backoff;
            consecutive_failures = 0;
            {
                let mut guard = active.lock().await;
                *guard = Some(session.clone());
            }
            let _ = event_tx.send(LinkEvent::Connected {
                device: session.remote_device().clone(),
                fingerprint: session.remote_fingerprint(),
                addr: target_addr,
            });

            let reason =
                drive_connected_session(&session, policy, &event_tx, &mut shutdown_rx).await;

            {
                let mut guard = active.lock().await;
                *guard = None;
            }
            session.close(&reason);
            let _ = event_tx.send(LinkEvent::Disconnected {
                addr: target_addr,
                reason,
            });
        } else {
            consecutive_failures = consecutive_failures.saturating_add(1);
            tokio::select! {
                _ = shutdown_rx.changed() => break,
                _ = addr_rx.changed() => {
                    backoff = policy.initial_backoff;
                    consecutive_failures = 0;
                }
                () = time::sleep(backoff) => {
                    // Keep the first few retries at `initial_backoff` for fast peer restarts
                    // and sleep-wake rebinds, then ramp exponentially up to `max_backoff`.
                    if consecutive_failures >= 4 {
                        backoff = (backoff * 2).min(policy.max_backoff);
                    }
                }
            }
        }
    }
}

async fn drive_connected_session(
    session: &PeerSession,
    policy: ReconnectPolicy,
    event_tx: &mpsc::UnboundedSender<LinkEvent>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> String {
    let mut hb_tick = time::interval(policy.heartbeat_interval);
    let started = Instant::now();
    let mut last_activity = Instant::now();

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => return "shutdown".to_owned(),
            _ = hb_tick.tick() => {
                if last_activity.elapsed() > policy.heartbeat_timeout {
                    return "heartbeat timeout".to_owned();
                }
                let elapsed_ms = started.elapsed().as_millis() as u64;
                if let Err(e) = session.send_control(&ControlMessage::Heartbeat { sent_at_ms: elapsed_ms }).await {
                    return format!("heartbeat send failed: {e}");
                }
            }
            res = session.recv_control() => {
                match res {
                    Ok(Some(msg)) => {
                        last_activity = Instant::now();
                        let _ = event_tx.send(LinkEvent::Control(msg));
                    }
                    Ok(None) => return "peer closed control stream".to_owned(),
                    Err(e) => return format!("control read error: {e}"),
                }
            }
            res = session.recv_datagram() => {
                match res {
                    Ok(frame) => {
                        last_activity = Instant::now();
                        let _ = event_tx.send(LinkEvent::Datagram(frame));
                    }
                    Err(e) => return format!("datagram read error: {e}"),
                }
            }
        }
    }
}
