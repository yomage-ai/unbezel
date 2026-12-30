//! A worker's stop signal is one-way. Each replacement gets a fresh signal.
use std::{
    sync::{
        Arc, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_proto::ControlMessage;
use unbezel_stream_transport::{
    MediaDatagramTransport, MicrosecondPacer, PacketBuf, PacketPool, ReceivedPacket,
    TelemetrySnapshot, TransportError, TransportKind,
};

#[derive(Debug)]
pub(super) struct WorkerStop {
    pub(super) flag: AtomicBool,
    delivery: OrderedMutex<()>,
}

impl Default for WorkerStop {
    fn default() -> Self {
        Self {
            flag: AtomicBool::new(false),
            delivery: OrderedMutex::new((), LockRank::WORKER_STOP, "WorkerStop::delivery"),
        }
    }
}

impl WorkerStop {
    pub(super) fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        // Drain at most the current nonblocking enqueue. Never wait here for
        // capture, encoding, transport shutdown or the worker thread itself.
        drop(self.delivery.lock().unwrap_or_else(PoisonError::into_inner));
    }

    pub(super) fn stopped(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    // OS calls admitted before cancellation can return later. Do not hold
    // delivery across a platform call. Its output must still pass submit().
    pub(super) fn admit_capture(&self) -> Result<(), String> {
        if self.stopped() {
            Err("sender stopped".to_owned())
        } else {
            Ok(())
        }
    }

    pub(super) fn submit<T>(&self, enqueue: impl FnOnce() -> T) -> Option<T> {
        let _guard = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        (!self.stopped()).then(enqueue)
    }

    pub(super) fn guard_control(
        self: &Arc<Self>,
        send: impl Fn(ControlMessage) -> Result<(), String> + Send + Sync + 'static,
    ) -> Arc<impl Fn(ControlMessage) -> Result<(), String> + Send + Sync + 'static> {
        let stop = Arc::clone(self);
        Arc::new(move |msg| {
            stop.submit(|| send(msg))
                .unwrap_or_else(|| Err("sender stopped".to_owned()))
        })
    }

    pub(super) fn guard_transport(
        self: &Arc<Self>,
        inner: Arc<dyn MediaDatagramTransport>,
    ) -> Arc<dyn MediaDatagramTransport> {
        Arc::new(SenderTransport {
            stop: Arc::clone(self),
            inner,
        })
    }
}

// Common to raw UDP, relay and QUIC, including FEC, retries, audio and cursor.
// Preserve the underlying pacing/backpressure signals and unconditional teardown.
#[derive(Debug)]
struct SenderTransport {
    stop: Arc<WorkerStop>,
    inner: Arc<dyn MediaDatagramTransport>,
}

impl MediaDatagramTransport for SenderTransport {
    fn send_packet(&self, packet: PacketBuf) -> Result<(), TransportError> {
        self.stop
            .submit(|| self.inner.send_packet(packet))
            .unwrap_or(Err(TransportError::Closed))
    }

    fn kind(&self) -> TransportKind {
        self.inner.kind()
    }
    fn pool(&self) -> &PacketPool {
        self.inner.pool()
    }
    fn max_datagram_payload(&self) -> usize {
        self.inner.max_datagram_payload()
    }
    fn active_mtu(&self) -> usize {
        self.inner.active_mtu()
    }
    fn tx_queue_len(&self) -> usize {
        self.inner.tx_queue_len()
    }
    fn tx_queue_capacity(&self) -> usize {
        self.inner.tx_queue_capacity()
    }
    fn pacing_controller(&self) -> Option<Arc<MicrosecondPacer>> {
        self.inner.pacing_controller()
    }
    fn try_recv_packet(&self) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.try_recv_packet()
    }
    fn recv_packet_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<ReceivedPacket>, TransportError> {
        self.inner.recv_packet_timeout(timeout)
    }
    fn try_recv_batch(
        &self,
        out: &mut Vec<ReceivedPacket>,
        max: usize,
    ) -> Result<usize, TransportError> {
        self.inner.try_recv_batch(out, max)
    }
    fn telemetry(&self) -> TelemetrySnapshot {
        self.inner.telemetry()
    }
    fn shutdown(&self) {
        self.inner.shutdown();
    }
}
